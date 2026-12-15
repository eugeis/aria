//! Named one-tap "channels": a radio station, an artist's whole catalog, a
//! playlist, or an album. The one model behind the web Channels view, voice
//! ("spiel [channel]"), and Smart Home (channels map to availableChannels).

use std::collections::BTreeMap;
use std::sync::Arc;

use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::{Json, Router};
use serde::Serialize;

use crate::state::AppState;

/// A named one-tap source: a live radio stream, or a track queue played with
/// a fixed mode (artist mixes shuffle + loop like radio; playlists/albums
/// play in order).
#[derive(Serialize, Clone)]
pub struct Channel {
    /// Parseable id, consumed by `resolve_channel`: `radio:<station>`,
    /// `artist:<collection>|<name>`, `playlist:<id>`,
    /// `album:<collection>|<artist>|<name>`.
    pub id: String,
    /// "radio" | "artist" | "playlist" | "album".
    pub kind: String,
    pub name: String,
    /// One-line subtitle ("Live", "12 Titel", the artist name).
    pub sub: String,
    /// Cover-art track id when available (the web renders /art/<id>).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub art_id: Option<u64>,
}

/// What a channel tunes into: a live stream or a queue of track ids.
pub enum ChannelTarget {
    Radio {
        name: String,
        url: String,
    },
    /// `shuffle` = radio-style artist mix.
    Queue {
        name: String,
        ids: Vec<u64>,
        shuffle: bool,
    },
}

fn artist_of(t: &aria_audio::Track) -> String {
    if t.artist.trim().is_empty() {
        "Unbekannt".to_string()
    } else {
        t.artist.trim().to_string()
    }
}

fn album_of(t: &aria_audio::Track) -> String {
    if t.album.trim().is_empty() {
        "Verschiedenes".to_string()
    } else {
        t.album.trim().to_string()
    }
}

/// All channels the caller sees: configured radio stations, every artist and
/// album in the library, and the caller's playlists.
pub fn build_channels(state: &AppState, user_key: &str, is_admin: bool) -> Vec<Channel> {
    let mut channels = Vec::new();

    for (name, _url) in &state.cfg.radio.stations {
        channels.push(Channel {
            id: format!("radio:{name}"),
            kind: "radio".into(),
            name: name.clone(),
            sub: "Live".into(),
            art_id: None,
        });
    }

    {
        let lib = state.library.read().unwrap();
        let mut artists: BTreeMap<(String, String), Vec<&aria_audio::Track>> = BTreeMap::new();
        for t in lib.iter() {
            artists
                .entry((t.collection.clone(), artist_of(t)))
                .or_default()
                .push(t);
        }
        for ((collection, artist), tracks) in &artists {
            let art_id = tracks.iter().find(|t| t.cover.is_some()).map(|t| t.id);
            channels.push(Channel {
                id: format!("artist:{collection}|{artist}"),
                kind: "artist".into(),
                name: artist.clone(),
                sub: format!("{} Titel", tracks.len()),
                art_id,
            });
            let mut albums: BTreeMap<String, Vec<&aria_audio::Track>> = BTreeMap::new();
            for t in tracks {
                albums.entry(album_of(t)).or_default().push(t);
            }
            for (album, al_tracks) in &albums {
                let art_id = al_tracks.iter().find(|t| t.cover.is_some()).map(|t| t.id);
                channels.push(Channel {
                    id: format!("album:{collection}|{artist}|{album}"),
                    kind: "album".into(),
                    name: album.clone(),
                    sub: artist.clone(),
                    art_id,
                });
            }
        }
    }

    for pl in state.playlists.summary(user_key, is_admin) {
        let count = pl["count"].as_u64().unwrap_or(0);
        if count == 0 {
            continue;
        }
        channels.push(Channel {
            id: format!("playlist:{}", pl["id"].as_str().unwrap_or_default()),
            kind: "playlist".into(),
            name: pl["name"].as_str().unwrap_or_default().to_string(),
            sub: format!("{count} Titel"),
            art_id: None,
        });
    }

    channels
}

/// Resolve a channel id to its playback target. Playlist channels are only
/// resolvable by their owner, group members (shared), or admins.
pub fn resolve_channel(
    state: &AppState,
    user_key: &str,
    is_admin: bool,
    id: &str,
) -> Option<ChannelTarget> {
    let (kind, rest) = id.split_once(':')?;
    match kind {
        "radio" => state
            .cfg
            .radio
            .stations
            .get(rest)
            .cloned()
            .map(|url| ChannelTarget::Radio {
                name: rest.to_string(),
                url,
            }),
        "artist" => {
            let (collection, artist) = rest.split_once('|')?;
            let lib = state.library.read().unwrap();
            let ids: Vec<u64> = lib
                .iter()
                .filter(|t| t.collection == collection && artist_of(t) == artist)
                .map(|t| t.id)
                .collect();
            (!ids.is_empty()).then_some(ChannelTarget::Queue {
                name: artist.to_string(),
                ids,
                shuffle: true,
            })
        }
        "album" => {
            // Album names may themselves contain '|' — split from the right.
            let (head, album) = rest.rsplit_once('|')?;
            let (collection, artist) = head.split_once('|')?;
            let lib = state.library.read().unwrap();
            let mut list: Vec<(Option<u32>, &str, u64)> = lib
                .iter()
                .filter(|t| {
                    t.collection == collection && artist_of(t) == artist && album_of(t) == album
                })
                .map(|t| (t.track_no, t.title.as_str(), t.id))
                .collect();
            list.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(b.1)));
            let ids: Vec<u64> = list.into_iter().map(|(_, _, id)| id).collect();
            (!ids.is_empty()).then_some(ChannelTarget::Queue {
                name: album.to_string(),
                ids,
                shuffle: false,
            })
        }
        "playlist" => {
            let pl = state.playlists.get(rest)?;
            if !(is_admin || pl.owner == user_key || pl.shared) {
                return None;
            }
            let ids: Vec<u64> = pl.items.iter().filter_map(|it| it.track_id).collect();
            (!ids.is_empty()).then_some(ChannelTarget::Queue {
                name: pl.name.clone(),
                ids,
                shuffle: false,
            })
        }
        _ => None,
    }
}

/// Exact case-insensitive channel-name match for voice; on a name collision
/// (same name in several collections) the larger catalog wins.
pub fn match_channel_name(
    state: &AppState,
    user_key: &str,
    is_admin: bool,
    query: &str,
) -> Option<Channel> {
    let q = query.trim().to_lowercase();
    if q.is_empty() {
        return None;
    }
    let mut best: Option<(usize, Channel)> = None;
    for ch in build_channels(state, user_key, is_admin) {
        if ch.name.to_lowercase() != q {
            continue;
        }
        let weight = match resolve_channel(state, user_key, is_admin, &ch.id) {
            Some(ChannelTarget::Queue { ids, .. }) => ids.len(),
            _ => 0,
        };
        match &best {
            Some((w, _)) if weight <= *w => {}
            _ => best = Some((weight, ch)),
        }
    }
    best.map(|(_, ch)| ch)
}

async fn handle_channels(State(state): State<Arc<AppState>>, headers: HeaderMap) -> Response {
    let Some(u) = crate::web::authorized(&state.cfg, &headers) else {
        return crate::web::denied();
    };
    let channels = build_channels(&state, &u.user_key(), u.role == "admin");
    Json(serde_json::json!({ "ok": true, "channels": channels })).into_response()
}

async fn handle_channel_queue(
    Path(id): Path<String>,
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
) -> Response {
    let Some(u) = crate::web::authorized(&state.cfg, &headers) else {
        return crate::web::denied();
    };
    let Some(target) = resolve_channel(&state, &u.user_key(), u.role == "admin", &id) else {
        return (
            StatusCode::NOT_FOUND,
            Json(serde_json::json!({ "ok": false, "error": "unknown channel" })),
        )
            .into_response();
    };
    match target {
        ChannelTarget::Radio { name, url } => Json(serde_json::json!({
            "ok": true,
            "kind": "radio",
            "name": name,
            "url": url,
        }))
        .into_response(),
        ChannelTarget::Queue { name, ids, shuffle } => {
            let lib = state.library.read().unwrap();
            let tracks: Vec<crate::music::TrackView> = ids
                .iter()
                .filter_map(|id| lib.get(*id).map(crate::music::track_view))
                .collect();
            Json(serde_json::json!({
                "ok": true,
                "kind": "queue",
                "name": name,
                "shuffle": shuffle,
                "tracks": tracks,
            }))
            .into_response()
        }
    }
}

pub fn routes() -> Router<Arc<AppState>> {
    Router::new()
        .route("/dl/channels", get(handle_channels))
        .route("/dl/channels/{id}/queue", get(handle_channel_queue))
}
