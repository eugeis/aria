//! aria-cast — Google Cast sender for Aria. Discovers Google speakers via
//! mDNS and drives them over the Cast v2 channel protocol (TLS 1.2, protobuf
//! `CastMessage` framing, device-auth handshake) — the protocol current
//! Google devices speak. A speaker has no Alexa-style AudioPlayer, so Aria
//! plays on it by handing it one of its own `/stream/{token}` URLs.

mod channel;
pub mod proto;

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

#[cfg(test)]
use rand::Rng;
use serde_json::{Value, json};
use thiserror::Error;

use crate::proto::CastMessage;

/// The TCP port every Google device uses for the cast channel. (The
/// `_googlezone` SRV port is a different service — zone presence, not cast.)
pub const CAST_PORT: u16 = 8009;

/// Service types Google speakers advertise, current through 2026 firmware:
/// the classic receiver service (new/old spelling) plus the zone service,
/// which 2026 speakers advertise instead of the receiver one.
const SERVICE_TYPES: [&str; 3] = ["_googlecast._tcp", "_google-cast._tcp", "_googlezone._tcp"];

#[derive(Debug, Error)]
pub enum CastError {
    #[error("no Cast device found {0}")]
    NotFound(String),
    #[error("connect failed: {0}")]
    Connect(String),
    #[error("protocol error: {0}")]
    Protocol(String),
    #[error("timeout: {0}")]
    Timeout(String),
}

/// A discovered (or pinned) Google Cast device.
#[derive(Debug, Clone)]
pub struct CastTarget {
    /// mDNS instance name (e.g. "Google Home in the kitchen").
    pub name: String,
    /// Friendly name from the `fn` TXT record (or the instance label).
    pub friendly: String,
    /// Model from the `md` TXT record.
    pub model: String,
    /// Cast channel endpoint (device IP + :8009).
    pub addr: SocketAddr,
}

/// Discover Google Cast devices on the LAN. Collects responders until
/// `timeout`, de-duplicated by address.
pub async fn discover(timeout: Duration) -> Result<Vec<CastTarget>, CastError> {
    let daemon = mdns_sd::ServiceDaemon::new()
        .map_err(|e| CastError::Protocol(format!("mdns init: {e}")))?;
    let shared = Arc::new(tokio::sync::Mutex::new(Vec::<CastTarget>::new()));
    let deadline = tokio::time::Instant::now() + timeout;
    let mut handles = Vec::new();
    for st in SERVICE_TYPES {
        // mdns-sd wants the fully-qualified service type (…._tcp.local.).
        let fq = format!("{st}.local.");
        match daemon.browse(&fq) {
            Ok(reader) => {
                let shared = Arc::clone(&shared);
                handles.push(tokio::spawn(async move {
                    loop {
                        let now = tokio::time::Instant::now();
                        if now >= deadline {
                            break;
                        }
                        match tokio::time::timeout(deadline - now, reader.recv_async()).await {
                            Ok(Ok(mdns_sd::ServiceEvent::ServiceResolved(info))) => {
                                if let Some(t) = target_from(st, &info) {
                                    let mut g = shared.lock().await;
                                    if !g.iter().any(|x| x.addr == t.addr) {
                                        g.push(t);
                                    }
                                }
                            }
                            Ok(Ok(_)) => {}
                            Ok(Err(_)) | Err(_) => break,
                        }
                    }
                }));
            }
            Err(e) => tracing::warn!("cast: mdns browse {fq}: {e}"),
        }
    }
    if handles.is_empty() {
        return Err(CastError::Protocol(
            "no cast service type could be browsed".into(),
        ));
    }
    for h in handles {
        let _ = h.await;
    }
    let out = shared.lock().await.clone();
    if out.is_empty() {
        return Err(CastError::NotFound(format!(
            "no cast responders within {timeout:?} (tried {})",
            SERVICE_TYPES.join(", ")
        )));
    }
    Ok(out)
}

fn target_from(service_type: &str, info: &mdns_sd::ServiceInfo) -> Option<CastTarget> {
    let ip = **info.get_addresses_v4().iter().next()?;
    let full = info.get_fullname().to_string();
    let label = full.split('.').next().unwrap_or(&full).to_string();
    let port = if service_type == "_googlezone._tcp" {
        CAST_PORT
    } else {
        info.get_port()
    };
    let friendly = info
        .get_property_val_str("fn")
        .map(str::to_string)
        .filter(|s| !s.is_empty())
        .unwrap_or(label.clone());
    let model = info
        .get_property_val_str("md")
        .map(str::to_string)
        .unwrap_or_else(|| {
            if service_type == "_googlezone._tcp" {
                "Google zone".into()
            } else {
                "Google Cast".into()
            }
        });
    Some(CastTarget {
        name: full,
        friendly,
        model,
        addr: SocketAddr::new(ip.into(), port),
    })
}

/// Resolve a configured `device` pin (mDNS instance name or `ip:port`) to a
/// target, or auto-discover when none is pinned.
pub async fn resolve(
    pinned: Option<&str>,
    discover_timeout: Duration,
) -> Result<CastTarget, CastError> {
    if let Some(p) = pinned.map(str::trim).filter(|s| !s.is_empty()) {
        if let Ok(addr) = p.parse::<SocketAddr>() {
            return Ok(CastTarget {
                name: p.to_string(),
                friendly: p.to_string(),
                model: "pinned".into(),
                addr,
            });
        }
    }
    let found = discover(discover_timeout).await?;
    if let Some(p) = pinned.map(str::trim).filter(|s| !s.is_empty()) {
        if let Some(t) = found
            .iter()
            .find(|t| t.name.contains(p) || t.friendly.eq_ignore_ascii_case(p))
        {
            return Ok(t.clone());
        }
    }
    found
        .into_iter()
        .next()
        .ok_or_else(|| CastError::NotFound("no device after discovery".into()))
}

/// A live Cast control session (one authenticated channel to a device).
pub struct CastSession {
    ch: channel::Channel,
    source_id: String,
    req: u64,
    transport_id: Option<String>,
}

/// The virtual-connection `CONNECT` payload a sender must open before
/// exchanging receiver/media messages. `conn_type` 0 = strong (the platform
/// `receiver-0`), 2 = invisible (an app transport). Fields match chromium's
/// CreateVirtualConnectionRequest.
fn virtual_connect_payload(conn_type: u32) -> Value {
    json!({
        "type": "CONNECT",
        "userAgent": "Aria/1.0 (X11; Linux x86_64)",
        "connType": conn_type,
        "origin": {},
        "senderInfo": {
            "sdkType": 2,
            "version": "1.0",
            "browserVersion": "1.0",
            "platform": 6,
            "connectionType": 1,
            "systemVersion": "X11; Linux x86_64"
        }
    })
}

impl CastSession {
    /// Stable sender id shared by every Aria Cast connection to a speaker, so
    /// Aria presents one logical "sender" for all its cast operations.
    const SENDER_ID: &str = "aria";

    pub async fn connect(addr: SocketAddr) -> Result<Self, CastError> {
        let source_id = Self::SENDER_ID.to_string();
        let mut ch = channel::Channel::tls_connect(addr).await?;
        ch.device_auth(&source_id).await?;
        let mut s = Self {
            ch,
            source_id,
            req: 0,
            transport_id: None,
        };
        s.virtual_connect(proto::DST_RECEIVER0, 0).await?;
        Ok(s)
    }

    #[cfg(test)]
    pub(crate) async fn connect_raw(addr: SocketAddr) -> Result<Self, CastError> {
        let source_id = random_id();
        let mut ch = channel::Channel::raw_connect(addr).await?;
        ch.device_auth(&source_id).await?;
        let mut s = Self {
            ch,
            source_id,
            req: 0,
            transport_id: None,
        };
        s.virtual_connect(proto::DST_RECEIVER0, 0).await?;
        Ok(s)
    }

    /// Convenience: resolve a target and play in one call.
    pub async fn play_on(
        pinned: Option<&str>,
        discover_timeout: Duration,
        url: &str,
        content_type: &str,
        title: &str,
        artist: &str,
        album: &str,
    ) -> Result<CastTarget, CastError> {
        let target = resolve(pinned, discover_timeout).await?;
        let mut session = Self::connect(target.addr).await?;
        session
            .play(url, content_type, title, artist, album)
            .await?;
        Ok(target)
    }

    fn next_id(&mut self) -> u64 {
        self.req = self.req.wrapping_add(1).max(1);
        self.req
    }

    /// Start playback of `url` (audio the device can fetch) as a music track.
    pub async fn play(
        &mut self,
        url: &str,
        content_type: &str,
        title: &str,
        artist: &str,
        album: &str,
    ) -> Result<(), CastError> {
        self.launch().await?;
        self.media_load(
            url,
            content_type,
            "BUFFERED",
            &json!({
                "metadataType": 2,
                "title": title,
                "artists": [{ "name": artist }],
                "albumName": album,
            }),
        )
        .await
    }

    /// Start a live/ongoing stream (e.g. internet radio) with generic metadata.
    pub async fn play_stream(
        &mut self,
        url: &str,
        content_type: &str,
        title: &str,
        subtitle: &str,
    ) -> Result<(), CastError> {
        self.launch().await?;
        self.media_load(
            url,
            content_type,
            "STREAM",
            &json!({ "metadataType": 0, "title": title, "subtitle": subtitle }),
        )
        .await
    }

    pub async fn pause(&mut self) -> Result<(), CastError> {
        self.media_cmd("PAUSE").await
    }

    pub async fn resume(&mut self) -> Result<(), CastError> {
        self.media_cmd("PLAY").await
    }

    pub async fn stop(&mut self) -> Result<(), CastError> {
        self.media_cmd("STOP").await
    }

    /// Set the media session's volume (0.0–1.0) and mute state on the active
    /// transport. Like the other session commands this needs the media app to
    /// be running (a cast in progress); fired while nothing is playing it
    /// surfaces as "no media app is running". The 2026 firmware rejects media
    /// commands that omit the mediaSessionId (INVALID_MEDIA_SESSION_ID), so the
    /// active session id is fetched first — exactly as `media_cmd` does.
    pub async fn set_volume(&mut self, level: f64, muted: bool) -> Result<(), CastError> {
        let tid = self.ensure_transport().await?;
        let sid = self.active_media_session_id(&tid).await;
        let mut p = json!({
            "type": "SET_VOLUME",
            "volume": { "level": level.clamp(0.0, 1.0), "muted": muted }
        });
        if let Some(sid) = sid {
            p["mediaSessionId"] = json!(sid);
        }
        self.request(proto::NS_MEDIA, &tid, &p, Duration::from_secs(6))
            .await?;
        Ok(())
    }

    /// The active media session id (a media GET_STATUS returns it), or None.
    /// Shared by the session commands that the firmware only accepts when
    /// targeted at an explicit session.
    async fn active_media_session_id(&mut self, tid: &str) -> Option<u64> {
        let v = self
            .request(
                proto::NS_MEDIA,
                tid,
                &json!({ "type": "GET_STATUS" }),
                Duration::from_secs(6),
            )
            .await
            .ok()?;
        v.get("status")
            .and_then(|s| s.as_array())
            .and_then(|a| a.first())
            .and_then(|s| s.get("mediaSessionId"))
            .and_then(|x| x.as_u64())
    }

    /// Open a virtual connection to `dest`. No reply is expected; a bad VC
    /// surfaces as a CLOSE on the next request.
    async fn virtual_connect(&mut self, dest: &str, conn_type: u32) -> Result<(), CastError> {
        let p = virtual_connect_payload(conn_type);
        self.ch
            .send(&CastMessage::text(
                &self.source_id,
                dest,
                proto::NS_CONNECTION,
                &p.to_string(),
            ))
            .await
    }

    /// Read the next protocol message, answering heartbeat PINGs and
    /// surfacing a receiver CLOSE as an error.
    async fn recv(&mut self, deadline: tokio::time::Instant) -> Result<CastMessage, CastError> {
        loop {
            let m = self.ch.recv_by(deadline).await?;
            if m.namespace == proto::NS_HEARTBEAT {
                let v: Value = serde_json::from_slice(&m.payload).unwrap_or(Value::Null);
                if v.get("type").and_then(|x| x.as_str()) == Some("PING") {
                    self.ch
                        .send(&CastMessage::text(
                            &self.source_id,
                            &m.source_id,
                            proto::NS_HEARTBEAT,
                            "{\"type\":\"PONG\"}",
                        ))
                        .await?;
                }
                continue;
            }
            if m.namespace == proto::NS_CONNECTION {
                let v: Value = serde_json::from_slice(&m.payload).unwrap_or(Value::Null);
                if v.get("type").and_then(|x| x.as_str()) == Some("CLOSE") {
                    return Err(CastError::Protocol(
                        "receiver closed the channel (tp.connection CLOSE)".into(),
                    ));
                }
                continue;
            }
            return Ok(m);
        }
    }

    /// Launch the media app (idempotent) and open its virtual connection.
    /// Returns the app's transportId.
    async fn launch(&mut self) -> Result<String, CastError> {
        if let Some(tid) = self.transport_id.clone() {
            return Ok(tid);
        }
        let id = self.next_id();
        let mut p = json!({ "type": "LAUNCH", "appId": proto::APP_MEDIA });
        p["requestId"] = json!(id);
        self.ch
            .send(&CastMessage::text(
                &self.source_id,
                proto::DST_RECEIVER0,
                proto::NS_RECEIVER,
                &p.to_string(),
            ))
            .await?;
        let deadline = tokio::time::Instant::now() + Duration::from_secs(15);
        loop {
            let m = self.recv(deadline).await?;
            if m.namespace != proto::NS_RECEIVER {
                continue;
            }
            let v: Value = match serde_json::from_slice(&m.payload) {
                Ok(v) => v,
                Err(_) => continue,
            };
            let rtype = v.get("type").and_then(|x| x.as_str()).unwrap_or("");
            if rtype == "INVALID_REQUEST" || rtype == "LAUNCH_ERROR" || rtype.ends_with("Error") {
                return Err(CastError::Protocol(format!("LAUNCH failed: {v:?}")));
            }
            if let Some(apps) = v
                .get("status")
                .and_then(|s| s.get("applications"))
                .and_then(|a| a.as_array())
            {
                if let Some(a) = apps
                    .iter()
                    .find(|a| a.get("appId").and_then(|x| x.as_str()) == Some(proto::APP_MEDIA))
                {
                    if let Some(tid) = a.get("transportId").and_then(|x| x.as_str()) {
                        let tid = tid.to_string();
                        self.virtual_connect(&tid, 2).await?;
                        self.transport_id = Some(tid.clone());
                        return Ok(tid);
                    }
                }
            }
        }
    }

    /// Find the running media app's transportId (for pause/resume/stop on a
    /// fresh session) and open its virtual connection.
    async fn ensure_transport(&mut self) -> Result<String, CastError> {
        if let Some(tid) = self.transport_id.clone() {
            return Ok(tid);
        }
        let v = self
            .request(
                proto::NS_RECEIVER,
                proto::DST_RECEIVER0,
                &json!({ "type": "GET_STATUS" }),
                Duration::from_secs(6),
            )
            .await?;
        if let Some(apps) = v
            .get("status")
            .and_then(|s| s.get("applications"))
            .and_then(|a| a.as_array())
        {
            if let Some(a) = apps
                .iter()
                .find(|a| a.get("appId").and_then(|x| x.as_str()) == Some(proto::APP_MEDIA))
            {
                if let Some(tid) = a.get("transportId").and_then(|x| x.as_str()) {
                    let tid = tid.to_string();
                    self.virtual_connect(&tid, 2).await?;
                    self.transport_id = Some(tid.clone());
                    return Ok(tid);
                }
            }
        }
        Err(CastError::NotFound(
            "no media app is running on the speaker (play something first)".into(),
        ))
    }

    async fn media_cmd(&mut self, t: &str) -> Result<(), CastError> {
        let tid = self.ensure_transport().await?;
        // The 2026 firmware rejects session commands (PAUSE/PLAY/STOP) that
        // omit the mediaSessionId with INVALID_MEDIA_SESSION_ID, so target the
        // active session explicitly (a media GET_STATUS returns it).
        let v = self
            .request(
                proto::NS_MEDIA,
                &tid,
                &json!({ "type": "GET_STATUS" }),
                Duration::from_secs(6),
            )
            .await?;
        let sid = v
            .get("status")
            .and_then(|s| s.as_array())
            .and_then(|a| a.first())
            .and_then(|s| s.get("mediaSessionId"))
            .and_then(|x| x.as_u64());
        let mut p = json!({ "type": t });
        if let Some(sid) = sid {
            p["mediaSessionId"] = json!(sid);
        }
        self.request(proto::NS_MEDIA, &tid, &p, Duration::from_secs(6))
            .await?;
        Ok(())
    }

    /// The speaker's media position: `(currentTime, expectedDuration, playerState)`
    /// in seconds. `expectedDuration` is 0 when the speaker can't report it (VBR /
    /// unknown-length stream) — the caller falls back to the track's known length.
    pub async fn status(&mut self) -> Result<(f64, f64, String), CastError> {
        let tid = self.ensure_transport().await?;
        let v = self
            .request(
                proto::NS_MEDIA,
                &tid,
                &json!({ "type": "GET_STATUS" }),
                Duration::from_secs(6),
            )
            .await?;
        let s = v
            .get("status")
            .and_then(|x| x.as_array())
            .and_then(|a| a.first())
            .ok_or_else(|| CastError::NotFound("no media status from speaker".into()))?;
        let current = s.get("currentTime").and_then(|x| x.as_f64()).unwrap_or(0.0);
        let duration = s
            .get("expectedDuration")
            .and_then(|x| x.as_f64())
            .unwrap_or(0.0);
        let state = s
            .get("playerState")
            .and_then(|x| x.as_str())
            .unwrap_or("IDLE")
            .to_string();
        Ok((current, duration, state))
    }

    async fn media_load(
        &mut self,
        url: &str,
        content_type: &str,
        stream_type: &str,
        metadata: &Value,
    ) -> Result<(), CastError> {
        let tid = self
            .transport_id
            .clone()
            .ok_or_else(|| CastError::Protocol("no transport id (launch before load)".into()))?;
        self.request(
            proto::NS_MEDIA,
            &tid,
            &json!({
                "type": "LOAD",
                "media": {
                    "contentId": url,
                    "streamType": stream_type,
                    "contentType": content_type,
                    "metadata": metadata,
                },
                "autoplay": true,
            }),
            Duration::from_secs(8),
        )
        .await?;
        Ok(())
    }

    /// Send a JSON request to `dest` on `ns` and wait for the reply matching
    /// its requestId.
    async fn request(
        &mut self,
        ns: &str,
        dest: &str,
        payload: &Value,
        timeout: Duration,
    ) -> Result<Value, CastError> {
        let id = self.next_id();
        let mut p = payload.clone();
        p["requestId"] = json!(id);
        self.ch
            .send(&CastMessage::text(
                &self.source_id,
                dest,
                ns,
                &p.to_string(),
            ))
            .await?;
        let deadline = tokio::time::Instant::now() + timeout;
        loop {
            let m = self.recv(deadline).await?;
            if m.namespace != ns {
                continue;
            }
            let v: Value = serde_json::from_slice(&m.payload)
                .map_err(|e| CastError::Protocol(e.to_string()))?;
            if v.get("requestId").and_then(|x| x.as_u64()) != Some(id) {
                continue;
            }
            let rtype = v.get("type").and_then(|x| x.as_str()).unwrap_or("");
            if rtype == "INVALID_REQUEST" || rtype.ends_with("Error") {
                return Err(CastError::Protocol(format!("request {id} failed: {v:?}")));
            }
            return Ok(v);
        }
    }
}

/// Build the stream URL a Cast target should fetch.
pub fn stream_url(base: &str, token: &str) -> String {
    format!("{base}/stream/{token}")
}

/// A random sender id (used by the test-only `connect_raw` + id-shape test).
#[cfg(test)]
fn random_id() -> String {
    let mut b = [0u8; 16];
    rand::rng().fill(&mut b);
    let mut s = String::with_capacity(36);
    for (i, x) in b.iter().enumerate() {
        if matches!(i, 4 | 6 | 8 | 10) {
            s.push('-');
        }
        s.push_str(&format!("{x:02x}"));
    }
    s
}

/// Protocol debugging against a live device (built with `--features diag`
/// only). Tests whether establishing the virtual connection — a `CONNECT` on
/// `tp.connection` to `receiver-0` — before GetStatus avoids the receiver's
/// `CLOSE`.
#[cfg(feature = "diag")]
pub mod diag {
    use std::net::SocketAddr;
    use std::time::Duration;

    use serde_json::{Value, json};

    use crate::channel;
    use crate::proto::{
        self, CastMessage, DST_RECEIVER0, NS_CONNECTION, NS_DEVICEAUTH, NS_RECEIVER,
    };

    const SENDER: &str = "sender-0";

    async fn pong(ch: &mut channel::Channel, src: &str) {
        let _ = ch
            .send(&CastMessage::text(
                SENDER,
                src,
                proto::NS_HEARTBEAT,
                "{\"type\":\"PONG\"}",
            ))
            .await;
    }

    fn connect_payload(conn_type: u32) -> String {
        json!({
            "type": "CONNECT",
            "userAgent": "Aria/1.0 (X11; Linux x86_64)",
            "connType": conn_type,
            "origin": {},
            "senderInfo": {
                "sdkType": 2,
                "version": "1.0",
                "browserVersion": "1.0",
                "platform": 6,
                "connectionType": 1,
                "systemVersion": "X11; Linux x86_64"
            }
        })
        .to_string()
    }

    async fn do_auth(ch: &mut channel::Channel, out: &mut String) {
        let nonce: [u8; 16] = rand::random();
        let msg = CastMessage::binary(
            SENDER,
            DST_RECEIVER0,
            NS_DEVICEAUTH,
            &proto::auth_challenge(&nonce),
        );
        if let Err(e) = ch.send(&msg).await {
            out.push_str(&format!("  send auth failed: {e}\n"));
            return;
        }
        let dl = tokio::time::Instant::now() + Duration::from_secs(8);
        match ch.recv_by(dl).await {
            Ok(m) => {
                out.push_str(&format!(
                    "  auth: ns={} src={} len={}\n",
                    m.namespace,
                    m.source_id,
                    m.payload.len()
                ));
                if m.namespace == NS_DEVICEAUTH {
                    if let Ok(fields) = proto::inspect(&m.payload) {
                        out.push_str("  auth fields: ");
                        for (n, len, _vi) in fields {
                            out.push_str(&format!("f{n}(len={len}) "));
                        }
                        out.push('\n');
                    }
                }
            }
            Err(e) => out.push_str(&format!("  auth recv: {e}\n")),
        }
    }

    /// Full play flow against a live device: auth + VC(platform) + LAUNCH +
    /// (wait for transportId) + VC(app) + LOAD. Prints every reply so the
    /// device's exact behaviour is visible.
    pub async fn diagnose_play(addr: SocketAddr) -> String {
        let mut out = String::new();
        out.push_str(&format!("##### play {addr} #####\n"));
        let mut ch = match channel::Channel::tls_connect(addr).await {
            Ok(c) => c,
            Err(e) => return format!("tls_connect failed: {e}\n"),
        };
        out.push_str("[1] device-auth\n");
        do_auth(&mut ch, &mut out).await;
        out.push_str("[2] VC -> receiver-0 (connType 0)\n");
        if let Err(e) = ch
            .send(&CastMessage::text(
                SENDER,
                DST_RECEIVER0,
                NS_CONNECTION,
                &connect_payload(0),
            ))
            .await
        {
            return out + &format!("  send VC failed: {e}\n");
        }
        out.push_str(&format!("[3] LAUNCH {}\n", proto::APP_MEDIA));
        let launch =
            json!({ "requestId": 10, "type": "LAUNCH", "appId": proto::APP_MEDIA }).to_string();
        if let Err(e) = ch
            .send(&CastMessage::text(
                SENDER,
                DST_RECEIVER0,
                NS_RECEIVER,
                &launch,
            ))
            .await
        {
            return out + &format!("  send LAUNCH failed: {e}\n");
        }
        out.push_str("[4] wait for RECEIVER_STATUS with transportId\n");
        let mut transport_id = String::new();
        let dl = tokio::time::Instant::now() + Duration::from_secs(10);
        loop {
            match ch.recv_by(dl).await {
                Ok(m) => {
                    out.push_str(&format!(
                        "  -> ns={} text={}\n",
                        m.namespace,
                        String::from_utf8_lossy(&m.payload)
                    ));
                    if m.namespace == proto::NS_HEARTBEAT {
                        pong(&mut ch, &m.source_id).await;
                        continue;
                    }
                    if m.namespace == NS_RECEIVER {
                        if let Ok(v) = serde_json::from_slice::<Value>(&m.payload) {
                            if let Some(apps) = v["status"]["applications"].as_array() {
                                if let Some(a) = apps
                                    .iter()
                                    .find(|a| a["appId"].as_str() == Some(proto::APP_MEDIA))
                                {
                                    if let Some(tid) = a["transportId"].as_str() {
                                        transport_id = tid.to_string();
                                        break;
                                    }
                                }
                            }
                        }
                    }
                }
                Err(e) => {
                    out.push_str(&format!("  recv: {e}\n"));
                    break;
                }
            }
        }
        out.push_str(&format!("[5] transport_id={transport_id}\n"));
        if transport_id.is_empty() {
            return out;
        }
        out.push_str("[6] VC -> transportId (connType 2)\n");
        if let Err(e) = ch
            .send(&CastMessage::text(
                SENDER,
                &transport_id,
                NS_CONNECTION,
                &connect_payload(2),
            ))
            .await
        {
            return out + &format!("  send VC(app) failed: {e}\n");
        }
        out.push_str("[7] LOAD (dummy stream url)\n");
        let load = json!({
            "requestId": 11,
            "type": "LOAD",
            "media": {
                "contentId": "http://192.168.11.63:31890/stream/DIAG",
                "streamType": "BUFFERED",
                "contentType": "audio/mpeg",
                "metadata": { "metadataType": 2, "title": "diag" }
            },
            "autoplay": true
        })
        .to_string();
        if let Err(e) = ch
            .send(&CastMessage::text(
                SENDER,
                &transport_id,
                crate::proto::NS_MEDIA,
                &load,
            ))
            .await
        {
            return out + &format!("  send LOAD failed: {e}\n");
        }
        out.push_str("[8] media responses\n");
        let dl = tokio::time::Instant::now() + Duration::from_secs(8);
        for _ in 0..4 {
            match ch.recv_by(dl).await {
                Ok(m) => {
                    out.push_str(&format!(
                        "  -> ns={} src={} text={}\n",
                        m.namespace,
                        m.source_id,
                        String::from_utf8_lossy(&m.payload)
                    ));
                    if m.namespace == crate::proto::NS_HEARTBEAT {
                        pong(&mut ch, &m.source_id).await;
                        continue;
                    }
                    if m.namespace == crate::proto::NS_MEDIA || m.namespace == NS_CONNECTION {
                        break;
                    }
                }
                Err(e) => {
                    out.push_str(&format!("  recv: {e}\n"));
                    break;
                }
            }
        }
        out
    }

    /// Read the current media state of a live device (no LOAD). auth +
    /// VC(platform) + receiver GET_STATUS -> media transportId + VC(app) +
    /// media GET_STATUS. Prints playerState / currentTime / title so real
    /// playback (vs. just an accepted LOAD) can be confirmed.
    pub async fn diagnose_status(addr: SocketAddr) -> String {
        let mut out = String::new();
        out.push_str(&format!("##### status {addr} #####\n"));
        let mut ch = match channel::Channel::tls_connect(addr).await {
            Ok(c) => c,
            Err(e) => return format!("tls_connect failed: {e}\n"),
        };
        out.push_str("[1] device-auth\n");
        do_auth(&mut ch, &mut out).await;
        out.push_str("[2] VC -> receiver-0 (connType 0)\n");
        if let Err(e) = ch
            .send(&CastMessage::text(
                SENDER,
                DST_RECEIVER0,
                NS_CONNECTION,
                &connect_payload(0),
            ))
            .await
        {
            return out + &format!("  send VC failed: {e}\n");
        }
        out.push_str("[3] GET_STATUS (receiver)\n");
        let gs = json!({ "requestId": 20, "type": "GET_STATUS" }).to_string();
        if let Err(e) = ch
            .send(&CastMessage::text(SENDER, DST_RECEIVER0, NS_RECEIVER, &gs))
            .await
        {
            return out + &format!("  send GET_STATUS failed: {e}\n");
        }
        out.push_str("[4] wait for RECEIVER_STATUS with media transportId\n");
        let mut transport_id = String::new();
        let dl = tokio::time::Instant::now() + Duration::from_secs(8);
        loop {
            match ch.recv_by(dl).await {
                Ok(m) => {
                    if m.namespace == proto::NS_HEARTBEAT {
                        pong(&mut ch, &m.source_id).await;
                        continue;
                    }
                    if m.namespace == NS_RECEIVER {
                        if let Ok(v) = serde_json::from_slice::<Value>(&m.payload) {
                            if let Some(apps) = v["status"]["applications"].as_array() {
                                out.push_str(&format!("  receiver apps ({}):\n", apps.len()));
                                for a in apps {
                                    out.push_str(&format!(
                                        "    appId={} transportId={} status={:?}\n",
                                        a["appId"].as_str().unwrap_or("?"),
                                        a["transportId"].as_str().unwrap_or("?"),
                                        a.get("status").and_then(|s| s.as_i64()),
                                    ));
                                }
                                if let Some(a) = apps
                                    .iter()
                                    .find(|a| a["appId"].as_str() == Some(proto::APP_MEDIA))
                                {
                                    if let Some(tid) = a["transportId"].as_str() {
                                        transport_id = tid.to_string();
                                        break;
                                    }
                                }
                            }
                        }
                        continue;
                    }
                    out.push_str(&format!(
                        "  -> ns={} text={}\n",
                        m.namespace,
                        String::from_utf8_lossy(&m.payload)
                    ));
                }
                Err(e) => {
                    out.push_str(&format!("  recv: {e}\n"));
                    break;
                }
            }
        }
        out.push_str(&format!("[5] transport_id={transport_id}\n"));
        if transport_id.is_empty() {
            out.push_str("  (no media app running — nothing to read)\n");
            return out;
        }
        out.push_str("[6] VC -> transportId (connType 2)\n");
        if let Err(e) = ch
            .send(&CastMessage::text(
                SENDER,
                &transport_id,
                NS_CONNECTION,
                &connect_payload(2),
            ))
            .await
        {
            return out + &format!("  send VC(app) failed: {e}\n");
        }
        out.push_str("[7] GET_STATUS (media)\n");
        let mgs = json!({ "requestId": 21, "type": "GET_STATUS" }).to_string();
        if let Err(e) = ch
            .send(&CastMessage::text(
                SENDER,
                &transport_id,
                crate::proto::NS_MEDIA,
                &mgs,
            ))
            .await
        {
            return out + &format!("  send media GET_STATUS failed: {e}\n");
        }
        out.push_str("[8] media status\n");
        let dl = tokio::time::Instant::now() + Duration::from_secs(8);
        loop {
            match ch.recv_by(dl).await {
                Ok(m) => {
                    if m.namespace == proto::NS_HEARTBEAT {
                        pong(&mut ch, &m.source_id).await;
                        continue;
                    }
                    out.push_str(&format!(
                        "  -> ns={} text={}\n",
                        m.namespace,
                        String::from_utf8_lossy(&m.payload)
                    ));
                    if m.namespace == crate::proto::NS_MEDIA {
                        break;
                    }
                }
                Err(e) => {
                    out.push_str(&format!("  recv: {e}\n"));
                    break;
                }
            }
        }
        out
    }

    /// Stop playback on a live device: auth + VC(platform) + receiver
    /// GET_STATUS -> media transportId + VC(app) + media STOP. Used to end an
    /// E2E test so the speaker doesn't keep playing.
    pub async fn diagnose_stop(addr: SocketAddr) -> String {
        let mut out = String::new();
        out.push_str(&format!("##### stop {addr} #####\n"));
        let mut ch = match channel::Channel::tls_connect(addr).await {
            Ok(c) => c,
            Err(e) => return format!("tls_connect failed: {e}\n"),
        };
        do_auth(&mut ch, &mut out).await;
        if let Err(e) = ch
            .send(&CastMessage::text(
                SENDER,
                DST_RECEIVER0,
                NS_CONNECTION,
                &connect_payload(0),
            ))
            .await
        {
            return out + &format!("  send VC failed: {e}\n");
        }
        let gs = json!({ "requestId": 30, "type": "GET_STATUS" }).to_string();
        if let Err(e) = ch
            .send(&CastMessage::text(SENDER, DST_RECEIVER0, NS_RECEIVER, &gs))
            .await
        {
            return out + &format!("  send GET_STATUS failed: {e}\n");
        }
        let mut transport_id = String::new();
        let dl = tokio::time::Instant::now() + Duration::from_secs(8);
        loop {
            match ch.recv_by(dl).await {
                Ok(m) => {
                    if m.namespace == proto::NS_HEARTBEAT {
                        pong(&mut ch, &m.source_id).await;
                        continue;
                    }
                    if m.namespace == NS_RECEIVER {
                        if let Ok(v) = serde_json::from_slice::<Value>(&m.payload) {
                            if let Some(apps) = v["status"]["applications"].as_array() {
                                if let Some(a) = apps
                                    .iter()
                                    .find(|a| a["appId"].as_str() == Some(proto::APP_MEDIA))
                                {
                                    if let Some(tid) = a["transportId"].as_str() {
                                        transport_id = tid.to_string();
                                        break;
                                    }
                                }
                            }
                        }
                        continue;
                    }
                }
                Err(e) => {
                    out.push_str(&format!("  recv: {e}\n"));
                    break;
                }
            }
        }
        if transport_id.is_empty() {
            out.push_str("  (no media app running — nothing to stop)\n");
            return out;
        }
        if let Err(e) = ch
            .send(&CastMessage::text(
                SENDER,
                &transport_id,
                NS_CONNECTION,
                &connect_payload(2),
            ))
            .await
        {
            return out + &format!("  send VC(app) failed: {e}\n");
        }
        let stop = json!({ "requestId": 31, "type": "STOP" }).to_string();
        if let Err(e) = ch
            .send(&CastMessage::text(
                SENDER,
                &transport_id,
                crate::proto::NS_MEDIA,
                &stop,
            ))
            .await
        {
            return out + &format!("  send STOP failed: {e}\n");
        }
        out.push_str(&format!("  STOP sent to transport_id={transport_id}\n"));
        out
    }

    pub async fn diagnose(addr: SocketAddr) -> String {
        diagnose_play(addr).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::proto;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    #[test]
    fn stream_url_shape() {
        assert_eq!(
            stream_url("http://192.168.1.10:8090", "abc"),
            "http://192.168.1.10:8090/stream/abc"
        );
    }

    #[test]
    fn random_id_shape() {
        let id = random_id();
        assert_eq!(id.len(), 36);
        assert_eq!(id.chars().filter(|c| *c == '-').count(), 4);
    }

    const TRANSPORT: &str = "mock-transport";

    /// Mock receiver speaking the real channel protocol over plain TCP (only
    /// TLS is skipped). Answers device-auth, the virtual-connection CONNECT,
    /// LAUNCH/GET_STATUS (with a running media app + transportId), media
    /// LOAD/PAUSE/PLAY/STOP, and heartbeat PING. In `close_mode` it answers
    /// auth but CLOSEs every following message — the 2026 speakers' refusal.
    async fn start_mock(
        close_mode: bool,
        tx: tokio::sync::mpsc::UnboundedSender<String>,
    ) -> SocketAddr {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let (mut tcp, _) = listener.accept().await.unwrap();
            loop {
                let mut hdr = [0u8; 4];
                if tcp.read_exact(&mut hdr).await.is_err() {
                    return;
                }
                let len = u32::from_be_bytes(hdr) as usize;
                if len > 1 << 20 {
                    return;
                }
                let mut body = vec![0u8; len];
                if tcp.read_exact(&mut body).await.is_err() {
                    return;
                }
                let msg = match proto::CastMessage::decode(&body) {
                    Ok(m) => m,
                    Err(_) => continue,
                };
                if msg.namespace == proto::NS_DEVICEAUTH {
                    let nonce = proto::parse_auth_challenge(&msg.payload).unwrap_or_default();
                    let dam = proto::mock_auth_response(&nonce);
                    let frame = proto::encode_frame(&proto::CastMessage::binary(
                        proto::DST_RECEIVER0,
                        &msg.source_id,
                        proto::NS_DEVICEAUTH,
                        &dam,
                    ));
                    if tcp.write_all(&frame).await.is_err() {
                        return;
                    }
                    continue;
                }
                if msg.namespace == proto::NS_HEARTBEAT {
                    let v: Value = serde_json::from_slice(&msg.payload).unwrap_or(Value::Null);
                    if v.get("type").and_then(|x| x.as_str()) == Some("PING") {
                        let frame = proto::encode_frame(&proto::CastMessage::text(
                            "receiver",
                            &msg.source_id,
                            proto::NS_HEARTBEAT,
                            "{\"type\":\"PONG\"}",
                        ));
                        if tcp.write_all(&frame).await.is_err() {
                            return;
                        }
                    }
                    continue;
                }
                let v: Value = serde_json::from_slice(&msg.payload).unwrap_or(Value::Null);
                let rid = v.get("requestId").and_then(|x| x.as_u64()).unwrap_or(0);
                let rtype = v.get("type").and_then(|x| x.as_str()).unwrap_or("");
                if close_mode {
                    let frame = proto::encode_frame(&proto::CastMessage::text(
                        "receiver",
                        &msg.source_id,
                        proto::NS_CONNECTION,
                        "{\"type\":\"CLOSE\"}",
                    ));
                    if tcp.write_all(&frame).await.is_err() {
                        return;
                    }
                    continue;
                }
                let status_with_app = json!({
                    "requestId": rid,
                    "status": {
                        "version": 2,
                        "applications": [{
                            "appId": proto::APP_MEDIA,
                            "displayName": "Default Media Receiver",
                            "transportId": TRANSPORT,
                            "sessionId": TRANSPORT
                        }],
                        "volume": { "level": 0.6, "muted": false }
                    },
                    "type": "RECEIVER_STATUS"
                })
                .to_string();
                let mns = msg.namespace.as_str();
                let frame = match (rtype, mns) {
                    ("CONNECT", _) => continue,
                    ("LAUNCH", _) | ("GET_STATUS", proto::NS_RECEIVER) => {
                        proto::encode_frame(&proto::CastMessage::text(
                            "receiver",
                            &msg.source_id,
                            proto::NS_RECEIVER,
                            &status_with_app,
                        ))
                    }
                    ("GET_STATUS", proto::NS_MEDIA) => {
                        proto::encode_frame(&proto::CastMessage::text(
                            TRANSPORT,
                            &msg.source_id,
                            proto::NS_MEDIA,
                            &json!({ "requestId": rid, "status": [{ "mediaSessionId": 42, "playerState": "PLAYING" }], "type": "MEDIA_STATUS" }).to_string(),
                        ))
                    }
                    ("LOAD", _) => {
                        if let Some(url) = v["media"]["contentId"].as_str() {
                            let _ = tx.send(url.to_string());
                        }
                        proto::encode_frame(&proto::CastMessage::text(
                            TRANSPORT,
                            &msg.source_id,
                            proto::NS_MEDIA,
                            &json!({ "requestId": rid, "status": [{ "mediaSessionId": 42, "playerState": "PLAYING" }], "type": "MEDIA_STATUS" }).to_string(),
                        ))
                    }
                    ("PAUSE", _) | ("PLAY", _) | ("STOP", _) => {
                        proto::encode_frame(&proto::CastMessage::text(
                            TRANSPORT,
                            &msg.source_id,
                            proto::NS_MEDIA,
                            &json!({ "requestId": rid, "status": [{ "mediaSessionId": 42, "playerState": "PAUSED" }], "type": "MEDIA_STATUS" }).to_string(),
                        ))
                    }
                    _ => continue,
                };
                if tcp.write_all(&frame).await.is_err() {
                    return;
                }
            }
        });
        addr
    }

    #[tokio::test]
    async fn e2e_play_against_mock_receiver() {
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<String>();
        let addr = start_mock(false, tx).await;
        let mut session = CastSession::connect_raw(addr).await.unwrap();
        session
            .play("http://aria/stream/TOKEN123", "audio/mpeg", "T", "A", "Al")
            .await
            .unwrap();
        assert_eq!(rx.try_recv().unwrap(), "http://aria/stream/TOKEN123");
        session.pause().await.unwrap();
        session.resume().await.unwrap();
        session.stop().await.unwrap();
    }

    #[tokio::test]
    async fn e2e_close_mode_reports_sender_rejection() {
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel::<String>();
        let addr = start_mock(true, tx).await;
        let mut session = CastSession::connect_raw(addr).await.unwrap();
        let err = session
            .play("http://aria/stream/T", "audio/mpeg", "T", "A", "Al")
            .await
            .unwrap_err();
        let msg = err.to_string();
        assert!(
            msg.contains("CLOSE"),
            "expected a CLOSE rejection, got: {msg}"
        );
    }
}
