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

use rand::Rng;
use serde_json::{json, Value};
use thiserror::Error;

use crate::proto::{CastMessage, NS_CONNECTION, NS_MEDIA, NS_RECEIVER};

/// The TCP port every Google device uses for the cast channel. (The
/// `_googlezone` SRV port is a different service — zone presence, not cast.)
pub const CAST_PORT: u16 = 8009;

/// Service types Google speakers advertise, current through 2026 firmware:
/// the classic receiver service (new/old spelling) plus the zone service,
/// which 2026 speakers advertise instead of the receiver one.
const SERVICE_TYPES: [&str; 3] = [
    "_googlecast._tcp",
    "_google-cast._tcp",
    "_googlezone._tcp",
];

/// The receiver app that plays audio (what Google Home speakers run).
const APP_MEDIA: &str = "DefaultMediaReceiver";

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
    let daemon =
        mdns_sd::ServiceDaemon::new().map_err(|e| CastError::Protocol(format!("mdns init: {e}")))?;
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
        return Err(CastError::Protocol("no cast service type could be browsed".into()));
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
}

impl CastSession {
    pub async fn connect(addr: SocketAddr) -> Result<Self, CastError> {
        let ch = channel::Channel::connect(addr).await?;
        Ok(Self {
            ch,
            source_id: random_id(),
            req: 0,
        })
    }

    #[cfg(test)]
    pub(crate) async fn connect_raw(addr: SocketAddr) -> Result<Self, CastError> {
        let ch = channel::Channel::connect_raw(addr).await?;
        Ok(Self {
            ch,
            source_id: random_id(),
            req: 0,
        })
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
        self.media_cmd("Pause").await
    }

    pub async fn resume(&mut self) -> Result<(), CastError> {
        self.media_cmd("Play").await
    }

    pub async fn stop(&mut self) -> Result<(), CastError> {
        self.media_cmd("Stop").await
    }

    async fn launch(&mut self) -> Result<(), CastError> {
        self.request(
            NS_RECEIVER,
            "receiver",
            &json!({
                "type": "launch",
                "applicationId": APP_MEDIA,
                "launchWithMediaInfo": false,
                "ignoreOffline": true,
            }),
            Duration::from_secs(15),
        )
        .await?;
        Ok(())
    }

    async fn media_cmd(&mut self, t: &str) -> Result<(), CastError> {
        self.request(NS_MEDIA, "media", &json!({ "type": t }), Duration::from_secs(6))
            .await?;
        Ok(())
    }

    async fn media_load(
        &mut self,
        url: &str,
        content_type: &str,
        stream_type: &str,
        metadata: &Value,
    ) -> Result<(), CastError> {
        self.request(
            NS_MEDIA,
            "media",
            &json!({
                "type": "Load",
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

    /// Send a JSON request on `ns`/`dest` and wait for the reply matching its
    /// requestId. A `tp.connection` CLOSE from the receiver is reported as a
    /// protocol error (the device declined the sender/session).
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
            .send(&CastMessage::text(&self.source_id, dest, ns, &p.to_string()))
            .await?;
        let deadline = tokio::time::Instant::now() + timeout;
        loop {
            let m = self.ch.recv_by(deadline).await?;
            if m.namespace == NS_CONNECTION {
                let v: Value = serde_json::from_slice(&m.payload).unwrap_or(Value::Null);
                if v.get("type").and_then(|x| x.as_str()) == Some("CLOSE") {
                    return Err(CastError::Protocol(
                        "receiver closed the channel (tp.connection CLOSE) — the device did not accept this sender"
                            .into(),
                    ));
                }
                continue;
            }
            if m.namespace != ns {
                continue;
            }
            let v: Value = serde_json::from_slice(&m.payload)
                .map_err(|e| CastError::Protocol(e.to_string()))?;
            if v.get("requestId").and_then(|x| x.as_u64()) != Some(id) {
                continue;
            }
            let rtype = v.get("type").and_then(|x| x.as_str()).unwrap_or("");
            let status = v.get("status").and_then(|x| x.as_str()).unwrap_or("");
            if rtype.ends_with("Error") || status == "error" {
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

/// A random sender id (the id the receiver addresses its replies to).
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

    /// Mock receiver speaking the real channel protocol over plain TCP (only
    /// TLS is skipped): answers the device-auth challenge with a nonce-echo
    /// response, then launch and media.Load. In `close_mode` it answers auth
    /// but CLOSEs every following message — exactly what the 2026 speakers
    /// do to senders they don't accept.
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
                let reply = |src: &str, dst: &str, ns: &str, payload: &str| {
                    proto::encode_frame(&proto::CastMessage::text(src, dst, ns, payload))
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
                let v: Value = serde_json::from_slice(&msg.payload).unwrap_or(Value::Null);
                let rid = v.get("requestId").and_then(|x| x.as_u64()).unwrap_or(0);
                let rtype = v.get("type").and_then(|x| x.as_str()).unwrap_or("");
                if close_mode {
                    let frame = reply(
                        "receiver",
                        &msg.source_id,
                        proto::NS_CONNECTION,
                        "{\"type\":\"CLOSE\"}",
                    );
                    if tcp.write_all(&frame).await.is_err() {
                        return;
                    }
                    continue;
                }
                let frame = match rtype {
                    "launch" => reply(
                        &msg.source_id,
                        "receiver",
                        proto::NS_RECEIVER,
                        &json!({ "requestId": rid, "status": "launched" }).to_string(),
                    ),
                    "Load" => {
                        if let Some(url) = v["media"]["contentId"].as_str() {
                            let _ = tx.send(url.to_string());
                        }
                        reply(
                            &msg.source_id,
                            "media",
                            proto::NS_MEDIA,
                            &json!({ "requestId": rid, "status": "OK", "mediaStatus": [{ "playerState": "PLAYING" }] })
                                .to_string(),
                        )
                    }
                    "Pause" | "Play" | "Stop" => reply(
                        &msg.source_id,
                        "media",
                        proto::NS_MEDIA,
                        &json!({ "requestId": rid, "currentTime": 1.0 }).to_string(),
                    ),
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
