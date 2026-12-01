//! aria-cast — Google Cast (Chromecast built-in) sender. Discovers
//! `_google-cast._tcp` speakers via mDNS and drives the Cast v2 media protocol
//! over the device's WebSocket. A Google Home speaker has no Alexa-style
//! AudioPlayer, so Aria plays on it by handing the speaker one of its own
//! `/stream/{token}` URLs and telling it to load+play them.

use std::net::SocketAddr;
use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use serde_json::{json, Value};
use thiserror::Error;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream};

type CastWs = WebSocketStream<MaybeTlsStream<tokio::net::TcpStream>>;

/// The mDNS service type Google Cast devices advertise.
pub const SERVICE: &str = "_google-cast._tcp";
/// The receiver app that plays audio/video (what Google Home speakers run).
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

/// A discovered Google Cast device.
#[derive(Debug, Clone)]
pub struct CastTarget {
    /// mDNS instance name (e.g. "Google Home in the kitchen").
    pub name: String,
    /// Friendly name from the `fn` TXT record.
    pub friendly: String,
    /// Model from the `md` TXT record.
    pub model: String,
    pub addr: SocketAddr,
}

/// Discover Google Cast devices on the LAN. Collects responders until
/// `timeout`, de-duplicated by address.
pub async fn discover(timeout: Duration) -> Result<Vec<CastTarget>, CastError> {
    let daemon =
        mdns_sd::ServiceDaemon::new().map_err(|e| CastError::Protocol(format!("mdns init: {e}")))?;
    // mdns-sd wants the fully-qualified service type (…._tcp.local.).
    let fq = format!("{SERVICE}.local.");
    let events = daemon
        .browse(&fq)
        .map_err(|e| CastError::Protocol(format!("mdns browse: {e}")))?;
    let mut out: Vec<CastTarget> = Vec::new();
    let deadline = tokio::time::Instant::now() + timeout;
    while tokio::time::Instant::now() < deadline {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        match tokio::time::timeout(remaining, events.recv_async()).await {
            Ok(Ok(mdns_sd::ServiceEvent::ServiceResolved(info))) => {
                if let Some(addr) = first_addr(&info) {
                    let t = CastTarget {
                        name: info.get_fullname().to_string(),
                        friendly: info
                            .get_property_val_str("fn")
                            .map(str::to_string)
                            .unwrap_or_default(),
                        model: info
                            .get_property_val_str("md")
                            .map(str::to_string)
                            .unwrap_or_default(),
                        addr,
                    };
                    if !out.iter().any(|x| x.addr == t.addr) {
                        out.push(t);
                    }
                }
            }
            Ok(Ok(_)) => continue,
            Ok(Err(_)) => break,
            Err(_) => break,
        }
    }
    if out.is_empty() {
        return Err(CastError::NotFound(format!(
            "no {SERVICE} responders within {timeout:?}"
        )));
    }
    Ok(out)
}

fn first_addr(info: &mdns_sd::ServiceInfo) -> Option<SocketAddr> {
    let port = info.get_port();
    let addrs = info.get_addresses_v4();
    addrs.iter().next().map(|ip| SocketAddr::new((**ip).into(), port))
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

/// A live Cast control session (one WebSocket to a device).
pub struct CastSession {
    ws: CastWs,
    req: u64,
}

impl CastSession {
    pub async fn connect(addr: SocketAddr) -> Result<Self, CastError> {
        let url = format!("ws://{addr}/");
        let (ws, _) = tokio_tungstenite::connect_async(&url)
            .await
            .map_err(|e| CastError::Connect(e.to_string()))?;
        Ok(Self { ws, req: 0 })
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
        self.media_load(url, content_type, title, artist, album).await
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
        let id = self.next_id();
        self.send(media_stream_msg(id, url, content_type, title, subtitle)).await?;
        self.await_response(id, Duration::from_secs(8)).await
    }

    /// A `media.*` transport command (Pause / Play / Stop) with no payload.
    async fn media_cmd(&mut self, name: &str) -> Result<(), CastError> {
        let id = self.next_id();
        self.send(json!({
            "requestId": id,
            "type": name,
            "namespace": "media",
            "destination": "receiver",
            "source": "aria",
            "parameters": {}
        }))
        .await?;
        self.await_response(id, Duration::from_secs(6)).await
    }

    pub async fn pause(&mut self) -> Result<(), CastError> {
        self.media_cmd("media.Pause").await
    }

    pub async fn resume(&mut self) -> Result<(), CastError> {
        self.media_cmd("media.Play").await
    }

    pub async fn stop(&mut self) -> Result<(), CastError> {
        self.media_cmd("media.Stop").await
    }

    async fn launch(&mut self) -> Result<(), CastError> {
        let id = self.next_id();
        self.send(launch_msg(id)).await?;
        Ok(())
    }

    async fn media_load(
        &mut self,
        url: &str,
        content_type: &str,
        title: &str,
        artist: &str,
        album: &str,
    ) -> Result<(), CastError> {
        let id = self.next_id();
        self.send(media_load_msg(id, url, content_type, title, artist, album)).await?;
        self.await_response(id, Duration::from_secs(8)).await
    }

    async fn send(&mut self, v: Value) -> Result<(), CastError> {
        self.ws
            .send(Message::Text(v.to_string().into()))
            .await
            .map_err(|e| CastError::Protocol(e.to_string()))
    }

    async fn await_response(&mut self, id: u64, timeout: Duration) -> Result<(), CastError> {
        let deadline = tokio::time::Instant::now() + timeout;
        loop {
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            if remaining.is_zero() {
                return Err(CastError::Timeout(format!("no response for request {id}")));
            }
            let frame = match tokio::time::timeout(remaining, self.ws.next()).await {
                Ok(Some(Ok(f))) => f,
                Ok(Some(Err(e))) => return Err(CastError::Protocol(e.to_string())),
                Ok(None) => return Err(CastError::Protocol("socket closed".into())),
                Err(_) => return Err(CastError::Timeout(format!("no response for request {id}"))),
            };
            match frame {
                Message::Ping(b) => {
                    self.ws.send(Message::Pong(b)).await.ok();
                    continue;
                }
                Message::Pong(_) => continue,
                Message::Close(_) => return Err(CastError::Protocol("closed".into())),
                Message::Binary(b) => {
                    if let Ok(v) = serde_json::from_slice::<Value>(&b) {
                        if v.get("requestId").and_then(|x| x.as_u64()) == Some(id) {
                            return respond(&v, id);
                        }
                    }
                }
                Message::Text(t) => {
                    if let Ok(v) = serde_json::from_str::<Value>(&t.to_string()) {
                        if v.get("requestId").and_then(|x| x.as_u64()) == Some(id) {
                            return respond(&v, id);
                        }
                    }
                }
                _ => {}
            }
        }
    }
}

fn respond(v: &Value, id: u64) -> Result<(), CastError> {
    let rtype = v.get("type").and_then(|x| x.as_str()).unwrap_or("");
    if rtype.ends_with("Error") {
        return Err(CastError::Protocol(format!("request {id} -> {rtype}: {v:?}")));
    }
    Ok(())
}

/// Build the stream URL a Cast target should fetch.
pub fn stream_url(base: &str, token: &str) -> String {
    format!("{base}/stream/{token}")
}

/// The Cast v2 `launch` system message (starts the media receiver app).
pub fn launch_msg(id: u64) -> Value {
    json!({
        "requestId": id,
        "type": "launch",
        "destination": "receiver",
        "source": "aria",
        "parameters": { "appId": APP_MEDIA, "lang": "de-DE" }
    })
}

/// The Cast v2 `media.LoadMediaById` message (starts audio playback).
pub fn media_load_msg(
    id: u64,
    url: &str,
    content_type: &str,
    title: &str,
    artist: &str,
    album: &str,
) -> Value {
    json!({
        "requestId": id,
        "type": "media.LoadMediaById",
        "namespace": "media",
        "destination": "receiver",
        "source": "aria",
        "parameters": {
            "media": {
                "contentId": url,
                "streamType": "BUFFERED",
                "contentType": content_type,
                "metadata": {
                    "metadataType": 2,
                    "title": title,
                    "artists": [{ "name": artist }],
                    "albumName": album
                }
            },
            "autoplay": true
        }
    })
}

/// The Cast v2 `media.LoadMediaById` for a live/ongoing stream (radio).
pub fn media_stream_msg(id: u64, url: &str, content_type: &str, title: &str, subtitle: &str) -> Value {
    json!({
        "requestId": id,
        "type": "media.LoadMediaById",
        "namespace": "media",
        "destination": "receiver",
        "source": "aria",
        "parameters": {
            "media": {
                "contentId": url,
                "streamType": "STREAM",
                "contentType": content_type,
                "metadata": { "metadataType": 0, "title": title, "subtitle": subtitle }
            },
            "autoplay": true
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stream_url_shape() {
        assert_eq!(
            stream_url("http://192.168.1.10:8090", "abc"),
            "http://192.168.1.10:8090/stream/abc"
        );
    }

    #[test]
    fn service_type() {
        assert_eq!(SERVICE, "_google-cast._tcp");
    }

    #[test]
    fn launch_message_shape() {
        let m = launch_msg(7);
        assert_eq!(m["type"], "launch");
        assert_eq!(m["requestId"], 7);
        assert_eq!(m["destination"], "receiver");
        assert_eq!(m["parameters"]["appId"], "DefaultMediaReceiver");
    }

    #[test]
    fn media_load_message_shape() {
        let m = media_load_msg(3, "http://h/stream/t", "audio/mpeg", "T", "A", "Al");
        assert_eq!(m["type"], "media.LoadMediaById");
        assert_eq!(m["namespace"], "media");
        assert_eq!(m["requestId"], 3);
        let media = &m["parameters"]["media"];
        assert_eq!(media["contentId"], "http://h/stream/t");
        assert_eq!(media["streamType"], "BUFFERED");
        assert_eq!(media["contentType"], "audio/mpeg");
        assert_eq!(media["metadata"]["metadataType"], 2);
        assert_eq!(media["metadata"]["title"], "T");
        assert_eq!(media["metadata"]["artists"][0]["name"], "A");
        assert_eq!(media["metadata"]["albumName"], "Al");
        assert_eq!(m["parameters"]["autoplay"], true);
    }

    /// E2E: spin up a mock Cast receiver (WS server answering launch +
    /// LoadMediaById, recording the content URL) and drive the real client
    /// through connect + play. Proves the protocol without a physical speaker.
    #[tokio::test]
    async fn e2e_cast_play_against_mock_receiver() {
        use tokio::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<String>();
        let server = tokio::spawn(async move {
            let (tcp, _) = match listener.accept().await {
                Ok(x) => x,
                Err(_) => return,
            };
            let mut ws = match tokio_tungstenite::accept_async(tcp).await {
                Ok(w) => w,
                Err(_) => return,
            };
            while let Some(Ok(Message::Text(t))) = ws.next().await {
                let Ok(v) = serde_json::from_str::<Value>(&t.to_string()) else { continue };
                let rtype = v.get("type").and_then(|x| x.as_str()).unwrap_or("");
                let rid = v.get("requestId").and_then(|x| x.as_u64()).unwrap_or(0);
                let ns = v.get("namespace").and_then(|x| x.as_str()).unwrap_or("");
                match rtype {
                    "launch" => {
                        let _ = ws
                            .send(Message::Text(
                                json!({"requestId": rid, "type": "launchSuccess", "status": "SUCCESS"})
                                    .to_string()
                                    .into(),
                            ))
                            .await;
                    }
                    "media.LoadMediaById" => {
                        let url = v["parameters"]["media"]["contentId"].as_str().unwrap_or("").to_string();
                        let _ = tx.send(url);
                        let _ = ws
                            .send(Message::Text(
                                json!({"requestId": rid, "type": "media.LoadMediaById", "namespace": ns, "status": "OK", "mediaSessionId": 1})
                                    .to_string()
                                    .into(),
                            ))
                            .await;
                    }
                    "ping" => {
                        let _ = ws
                            .send(Message::Text(json!({"type": "pong"}).to_string().into()))
                            .await;
                    }
                    _ => {}
                }
            }
        });

        let mut session = CastSession::connect(addr).await.unwrap();
        session
            .play("http://aria/stream/TOKEN123", "audio/mpeg", "T", "A", "Al")
            .await
            .unwrap();

        let got = rx.try_recv().unwrap_or_default();
        assert_eq!(got, "http://aria/stream/TOKEN123");
        // Don't await the server: it's blocked reading the WS and would
        // deadlock the single-threaded test runtime. Abort to clean up.
        server.abort();
    }
}
