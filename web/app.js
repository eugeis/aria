// Aria — Musik & Downloads. Vanilla SPA (no build step), served by the
// brain (hydration: vanilla); the /dl API lives in the adapter sidecar
// (same origin, split at the ingress).
"use strict";

const $ = (id) => document.getElementById(id);

let collections = [];
let library = null;          // cached /dl/library
let playlistsCache = [];     // cached /dl/playlists
let openPlaylist = null;     // current detail view {id, name, items:[...]}
let searchMode = "library";
let searchHits = [];         // current result rows (playable or youtube)
let queueTimer = null;

// ── service worker: proactive update check ─────────────────────────────────
// The rendered sw.js carries a per-deploy VERSION stamp (deploy/stamp-sw.sh),
// so forcing a check on each load finds new bytes and lets the new worker take
// over (it skipWaiting + clients.claim). This makes a deploy reach the client
// on the next navigation instead of waiting for the browser's throttled
// (~24h) automatic SW update check. No auto-reload: the current page keeps
// running its own code until the user's next load, which then gets the fresh
// shell from the updated worker.
if ("serviceWorker" in navigator) {
  navigator.serviceWorker.getRegistration().then((reg) => reg && reg.update()).catch(() => {});
}

// ── build badge + app reload ──────────────────────────────────────────────
// /version.json is embedded in the RUNNING binary (stamped per deploy by
// deploy/stamp-version.sh), so the badge shows exactly what this browser is
// executing — the aria commit, the mosaic revision that rendered it, and the
// build time. The reload button is the no-DevTools escape hatch for a stuck
// shell: it drops every service worker + cache, then reloads from the network
// (a unique query param defeats any remaining HTTP-cache copy of the document).
(async function showBuildBadge() {
  try {
    const r = await fetch("/version.json", { cache: "no-store" });
    const v = await r.json();
    const el = $("build-badge");
    if (!el || !v || !v.aria) return;
    const aria = String(v.aria).slice(0, 7);
    const mosaic = String(v.mosaic).slice(0, 7);
    const d = new Date(v.built);
    const ts = isNaN(d) ? "" :
      " · " + d.toLocaleDateString("de-DE", { day: "2-digit", month: "2-digit" }) +
      " " + d.toLocaleTimeString("de-DE", { hour: "2-digit", minute: "2-digit" });
    el.querySelector(".bb-full").textContent = `aria ${aria} · mosaic ${mosaic}${ts}`;
    el.querySelector(".bb-short").textContent = `aria ${aria}`;
    el.title = `aria    ${v.aria}\nmosaic  ${v.mosaic}\nbuilt   ${v.built}`;
  } catch (e) {}
})();

$("btn-app-reload").addEventListener("click", async () => {
  try {
    if ("serviceWorker" in navigator) {
      const regs = await navigator.serviceWorker.getRegistrations();
      await Promise.all(regs.map((reg) => reg.unregister()));
    }
    if ("caches" in window) {
      const keys = await caches.keys();
      await Promise.all(keys.map((k) => caches.delete(k)));
    }
  } catch (e) {}
  location.href = location.pathname + "?fresh=" + Date.now();
});

// ── player ────────────────────────────────────────────────────────────────
// Transport semantics follow spotifast (sync/spotifast.md L1): repeat is
// off | context | track; picking another song BY HAND auto-drops
// repeat-track → context; "previous" restarts the track when ≥ 3 s in;
// shuffle reorders the context (current first). The state persists.
const player = {
  audio: new Audio(),
  context: [],   // [{id, title, artist, art?}] — the "now playing" list
  idx: -1,
  shuffle: false,
  repeat: "off",        // off | context | track
  order: null,          // shuffled index order (current first) when shuffling
  confirmSent: false,   // duration-aware recent confirm sent for this track
  msMeta: null,         // last Media Session metadata
};
const PLAYER_STORE = "aria.player";
function loadPlayerPrefs() {
  try {
    const p = JSON.parse(localStorage.getItem(PLAYER_STORE) || "{}");
    player.shuffle = !!p.shuffle;
    player.repeat = ["off", "context", "track"].includes(p.repeat) ? p.repeat : "off";
  } catch (e) {}
}
function savePlayerPrefs() {
  try { localStorage.setItem(PLAYER_STORE, JSON.stringify({ shuffle: player.shuffle, repeat: player.repeat })); } catch (e) {}
}
function shuffleOrder(fromIdx) {
  const rest = [];
  for (let i = 0; i < player.context.length; i++) if (i !== fromIdx) rest.push(i);
  for (let i = rest.length - 1; i > 0; i--) {
    const j = Math.floor(Math.random() * (i + 1));
    [rest[i], rest[j]] = [rest[j], rest[i]];
  }
  return [fromIdx, ...rest];
}
function syncTransportButtons() {
  const s = $("pp-shuffle");
  const r = $("pp-repeat");
  if (!s || !r) return;
  s.classList.toggle("on", player.shuffle);
  s.title = player.shuffle ? "Zufall: an (aus)" : "Zufall abspielen";
  r.classList.toggle("on", player.repeat !== "off");
  r.textContent = player.repeat === "track" ? "🔂" : "🔁";
  r.title =
    player.repeat === "off" ? "Wiederholen: aus" :
    player.repeat === "context" ? "Wiederholen: Liste (nächste: Titel)" :
    "Wiederholen: Titel (nächste: Liste)";
}
function leaveRepeatOne() {
  if (player.repeat === "track") {
    player.repeat = "context";
    savePlayerPrefs();
    syncTransportButtons();
  }
}
loadPlayerPrefs();

function fmtDur(secs) {
  if (secs == null) return "–";
  secs = Math.floor(secs);
  const h = Math.floor(secs / 3600);
  const m = Math.floor((secs % 3600) / 60);
  const s = secs % 60;
  return h ? `${h}:${String(m).padStart(2, "0")}:${String(s).padStart(2, "0")}` : `${m}:${String(s).padStart(2, "0")}`;
}

function fmtMs(ms) { return fmtDur(ms / 1000); }

function esc(s) {
  return String(s ?? "").replace(/[&<>"']/g, (c) => ({ "&": "&amp;", "<": "&lt;", ">": "&gt;", '"': "&quot;", "'": "&#39;" }[c]));
}

function toast(msg, isError = false) {
  const t = $("toast");
  t.textContent = msg;
  t.classList.toggle("error", isError);
  t.classList.remove("hidden");
  clearTimeout(toast._t);
  toast._t = setTimeout(() => t.classList.add("hidden"), 4000);
}

// One uniform session: the MosaicLogin part (ADR 0174, /login.js — emitted
// by the web lens, the same card the bible app uses) owns the brain's JWT:
// localStorage "mosaic_token" + the cookie bridge (the HttpOnly mosaic_token
// cookie from SSO rides same-origin fetches; /api/auth/me echoes it into a
// stored Bearer; the adapter reads the cookie directly). Every api() call
// carries that token.
async function api(path, opts = {}) {
  // Stringified JSON bodies are still JSON — the server must see the
  // Content-Type or the axum Json extractor answers 415. Caller headers win.
  const headers = { ...(opts.headers || {}) };
  const tok = MosaicLogin.token();
  if (tok && !headers["Authorization"]) headers["Authorization"] = `Bearer ${tok}`;
  if (opts.body !== undefined && !(opts.body instanceof FormData) && !headers["Content-Type"]) {
    headers["Content-Type"] = "application/json";
  }
  const res = await fetch(path, { ...opts, headers });
  const data = await res.json().catch(() => ({}));
  if (!res.ok || data.ok === false) {
    throw new Error(data.error || data.errors?.join(" ") || `HTTP ${res.status}`);
  }
  return data;
}

// ── offline write sync (the ADR 0179 pattern, the bible offline-db) ───────
// Adapter mutations made while offline are queued in the IndexedDB synclog
// (JSON string per op) and replayed IN ORDER on reconnect/boot. A replay
// that fails with a server error (4xx) is dropped (already applied / no
// longer valid); a network failure keeps the op queued.
let syncSeq = 0;
function isNetDown(e) {
  return e instanceof TypeError || /fetch|network|failed to fetch/i.test(String(e && e.message || ""));
}
async function dlMutate(path, method, body) {
  try {
    return await api(path, { method, body: body !== undefined ? JSON.stringify(body) : undefined });
  } catch (e) {
    if (!isNetDown(e)) throw e;
    const id = `s${Date.now()}_${++syncSeq}`;
    await window.AriaOfflineDB.put("synclog", id, JSON.stringify({ path, method, body })).catch(() => {});
    updateSyncBadge();
    toast("Offline — die Änderung wird nach dem Reconnect gesendet.");
    return { queued: true };
  }
}
async function flushSynclog() {
  if (!MosaicLogin.token()) return; // mutations need a session
  let keys = [];
  try { keys = (await window.AriaOfflineDB.keys("synclog")) || []; } catch (e) { return; }
  keys.sort();
  let replayed = 0;
  for (const k of keys) {
    let op;
    try { op = JSON.parse(await window.AriaOfflineDB.get("synclog", k)); } catch (e) { continue; }
    try {
      await api(op.path, { method: op.method, body: op.body !== undefined ? JSON.stringify(op.body) : undefined });
      await window.AriaOfflineDB.del("synclog", k);
      replayed++;
    } catch (e) {
      if (isNetDown(e)) break; // still offline — keep the rest queued
      await window.AriaOfflineDB.del("synclog", k).catch(() => {}); // 4xx — drop
    }
  }
  if (replayed) {
    toast(`${replayed} Offline-Änderung${replayed === 1 ? "" : "en"} gesendet.`);
    const q = await api("/dl/queue").catch(() => ({ items: [] }));
    renderQueue(q.items || []);
    loadPlaylists();
  }
  updateSyncBadge();
}
async function updateSyncBadge() {
  const badge = $("sync-badge");
  if (!badge) return;
  let n = 0;
  try { n = ((await window.AriaOfflineDB.keys("synclog")) || []).length; } catch (e) {}
  badge.textContent = n ? `⛅ ${n} offline` : "";
  badge.classList.toggle("hidden", !n);
}
window.addEventListener("online", () => flushSynclog());

function playlistSelectHtml(selected = "") {
  // Only playlists the caller may EDIT (own, or admin) — adding to someone
  // else's shared playlist would be a 404.
  const editable = playlistsCache.filter((p) => p.is_mine || !isReadOnly());
  return `<select id="add-pl-select" class="pl-select">${
    editable.map((p) => `<option value="${p.id}" ${p.id === selected ? "selected" : ""}>${esc(p.name)}${p.shared ? " (geteilt)" : ""}</option>`).join("")
  }</select>`;
}

// ── player ────────────────────────────────────────────────────────────────

// manual defaults true: every explicit start (album, playlist, a single
// track, a search row) is "picking a song by hand" and drops repeat-track →
// context (spotifast's rule). Only the automatic end-of-track advance uses
// playerNext(false).
async function playContext(list, idx, manual = true) {
  if (!list.length) return;
  if (manual) leaveRepeatOne();
  player.context = list;
  player.idx = idx;
  if (player.shuffle) player.order = shuffleOrder(idx);
  else player.order = null;
  await playCurrent();
}

async function playCurrent() {
  const cur = player.context[player.idx];
  if (!cur) return;
  player.confirmSent = false;
  updatePlayerBar();
  try {
    msTrack(cur);
    renderRail();
    // Album art for the current track (embedded or enrichment-embedded)
    const artBox = $("player-art");
    if (cur.has_art) {
      const img = new Image();
      img.onload = () => {
        artBox.innerHTML = "";
        artBox.classList.add("has-art");
        artBox.appendChild(img);
      };
      img.onerror = () => { artBox.classList.remove("has-art"); artBox.textContent = "♫"; };
      img.src = `/art/${cur.id}`;
    } else {
      artBox.classList.remove("has-art");
      artBox.textContent = "♫";
    }
    let url;
    if (cur.path) {
      // Offline entry: cache-first blob URL (works without a connection).
      url = await MosaicOffline.url(cur.path);
    } else {
      const r = await api("/dl/play", { method: "POST", body: JSON.stringify({ id: cur.id }) });
      url = r.url;
    }
    player.audio.src = url;
    await player.audio.play();
  } catch (e) {
    toast(`Abspielen fehlgeschlagen: ${e.message}`, true);
  }
}

async function playTrackId(id) {
  const t = library?.collections?.flatMap((c) => c.artists.flatMap((a) => a.albums.flatMap((al) => al.tracks)))?.find((x) => x.id === id);
  const list = t ? [t] : [{ id, title: "?", artist: "" }];
  await playContext(list, 0);
}

// The desktop right rail (ADR 0168 `layout: app` window model): "Now
// Playing" + the next tracks of the current playback context. Updated from
// playCurrent(); hidden below 1280px (the mobile full player covers it).
function renderRail() {
  const cur = player.context?.[player.idx];
  if (!cur) return;
  $("rail-title").textContent = cur.title;
  $("rail-artist").textContent = [cur.artist, cur.album].filter(Boolean).join(" – ");
  // File actions on the now-playing track (library tracks only, like the bar).
  const railFile = cur.id != null;
  const rdl = $("rail-dl"), rshare = $("rail-share");
  if (rdl) rdl.classList.toggle("hidden", !railFile);
  if (rshare) rshare.classList.toggle("hidden", !railFile);
  const art = $("rail-art");
  if (cur.has_art) {
    const img = new Image();
    img.onload = () => { art.innerHTML = ""; art.classList.add("has-art"); art.appendChild(img); };
    img.onerror = () => { art.classList.remove("has-art"); art.textContent = "♫"; };
    img.src = `/art/${cur.id}`;
  } else {
    art.classList.remove("has-art");
    art.textContent = "♫";
  }
  const start = player.idx + 1;
  const next = player.context.slice(start, start + 12);
  $("rail-queue").innerHTML = next.length
    ? next
        .map(
          (t, i) =>
            `<div class="rq-row" data-idx="${start + i}" title="${esc(t.title)}${t.artist ? " – " + esc(t.artist) : ""}">` +
            `<span class="rq-n">${i + 1}</span>` +
            `<span class="rq-t"><b>${esc(t.title)}</b>${t.artist ? ` <span>· ${esc(t.artist)}</span>` : ""}</span>` +
            `<span class="rq-actions">${trackFileButtons(t)}</span></div>`
        )
        .join("")
    : `<div class="rail-empty">Ende der Wiedergabeliste</div>`;
  document.querySelectorAll("#rail-queue .rq-row").forEach((r) =>
    r.addEventListener("click", () => {
      leaveRepeatOne(); // a hand-picked jump within the context
      player.idx = Number(r.dataset.idx);
      playCurrent();
    })
  );
}

// Media Session (ADR 0172 — the lens emits /media-session.js; the 1/s
// position throttle lives in the bridge, not here).
function msUpdate() {
  if (!window.MosaicMediaSession || !player.msMeta) return;
  // Live streams report duration Infinity — the media session wants finite.
  const dur = isFinite(player.audio.duration) ? player.audio.duration : 0;
  MosaicMediaSession.update({ ...player.msMeta, duration: dur });
}
function msTrack(cur) {
  player.msMeta = {
    title: cur.title,
    artist: cur.artist || "",
    album: cur.album || "",
    artwork: cur.has_art ? `/art/${cur.id}` : undefined,
  };
  if (!window.MosaicMediaSession) return;
  msUpdate();
  MosaicMediaSession.playing(0);
}

function stopAtEnd() {
  player.audio.pause();
  player.audio.currentTime = 0;
  if (window.MosaicMediaSession) MosaicMediaSession.stopped();
}

// manual = the user (or the OS transport) picked the direction; a manual
// song change drops repeat-track → context (spotifast's rule).
// prev/next are context-first, then history: when the current context is
// exhausted they fall back to the caller's recent play history (per-user,
// GET /dl/recent) so the player never dead-ends.
function libTrack(id) {
  return (
    library?.collections?.flatMap((c) =>
      c.artists.flatMap((a) => a.albums.flatMap((al) => al.tracks)),
    )?.find((x) => x.id === id) || null
  );
}
async function loadRecentHistory() {
  try {
    const r = await api("/dl/recent");
    return (r.items || []).filter(
      (e) => e.kind === "play" && e.track_id != null && libTrack(e.track_id),
    );
  } catch {
    return [];
  }
}
// Adopt the most recent played song not already in the current context.
async function nextFromHistory() {
  const hist = await loadRecentHistory();
  if (!hist.length) return false;
  const contextIds = new Set(player.context.map((t) => t.id));
  const cur = player.context[player.idx];
  const next = hist.find((e) => !contextIds.has(e.track_id) && e.track_id !== cur?.id);
  if (!next) return false;
  player.context = hist.map((e) => ({ id: e.track_id, title: e.title, artist: e.artist }));
  player.idx = player.context.findIndex((t) => t.id === next.track_id);
  player.order = null;
  await playCurrent();
  return true;
}
// The song played just before the current track in the recent history.
async function prevFromHistory() {
  const hist = await loadRecentHistory();
  if (!hist.length) return false;
  const cur = player.context[player.idx];
  if (!cur) return false;
  const i = hist.findIndex((e) => e.track_id === cur.id);
  const prev = i >= 0 ? hist[i + 1] : hist.find((e) => e.track_id !== cur.id);
  if (!prev) return false;
  await playTrackId(prev.track_id);
  return true;
}
function playerNext(manual = false) {
  const n = player.context.length;
  if (!n) return;
  if (manual) leaveRepeatOne();
  if (player.repeat === "track" && !manual) {
    playCurrent(); // repeat the current track
    return;
  }
  if (player.order) {
    let p = player.order.indexOf(player.idx);
    if (p < 0) {
      // stale order (defensive): rebuild from the current position
      player.order = shuffleOrder(Math.max(player.idx, 0));
      p = player.order.indexOf(player.idx);
    }
    if (p >= 0 && p < player.order.length - 1) {
      player.idx = player.order[p + 1];
      playCurrent();
      return;
    }
    if (player.repeat === "context") {
      player.order = shuffleOrder(Math.max(player.idx, 0));
      player.idx = player.order[0];
      playCurrent();
      return;
    }
    nextFromHistory().then((ok) => {
      if (!ok) stopAtEnd();
    });
    return;
  }
  if (player.idx < n - 1) {
    player.idx += 1;
    playCurrent();
    return;
  }
  if (player.repeat === "context") {
    player.idx = 0;
    playCurrent();
    return;
  }
  // context exhausted: continue from the user's recent play history
  nextFromHistory().then((ok) => {
    if (!ok) stopAtEnd();
  });
}

function playerPrev() {
  const a = player.audio;
  // First track of the context: fall back to the song played just before it
  // in the user's recent history (context-first, then history).
  if (player.idx === 0) {
    prevFromHistory().then((ok) => {
      if (!ok) {
        a.currentTime = 0;
        if (a.paused) a.play();
      }
    });
    return;
  }
  // Restart when ≥ 3 s in (spotifast's RESTART_BEFORE_PREVIOUS).
  if (a.currentTime >= 3) {
    a.currentTime = 0;
    if (a.paused) a.play();
    return;
  }
  if (player.order) {
    const p = player.order.indexOf(player.idx);
    if (p > 0) {
      player.idx = player.order[p - 1];
      playCurrent();
      return;
    }
  } else {
    player.idx -= 1;
    playCurrent();
    return;
  }
  a.currentTime = 0;
}

$("pp-shuffle").addEventListener("click", () => {
  player.shuffle = !player.shuffle;
  player.order = player.shuffle
    ? shuffleOrder(Math.max(player.idx, 0))
    : null;
  if (isCasting()) castState.order = player.shuffle ? shuffleFor(castState.context, castState.idx) : null;
  savePlayerPrefs();
  syncTransportButtons();
});
$("pp-repeat").addEventListener("click", () => {
  player.repeat =
    player.repeat === "off" ? "context" : player.repeat === "context" ? "track" : "off";
  savePlayerPrefs();
  syncTransportButtons();
});
syncTransportButtons();

player.audio.addEventListener("play", () => {
  updatePlayerBar();
  if (window.MosaicMediaSession) MosaicMediaSession.playing(player.audio.currentTime);
});
player.audio.addEventListener("pause", () => {
  updatePlayerBar();
  if (window.MosaicMediaSession) MosaicMediaSession.paused(player.audio.currentTime);
});
// The <audio> element may not expose a duration (VBR MP3s without a Xing
// header, or a chunked stream): fall back to the duration the library scanned.
function playerDuration() {
  const a = player.audio.duration;
  if (isFinite(a) && a > 0) return a;
  const cur = player.context?.[player.idx];
  return cur && cur.duration_ms ? cur.duration_ms / 1000 : 0;
}
player.audio.addEventListener("ended", () => playerNext(false));
player.audio.addEventListener("loadedmetadata", msUpdate);
player.audio.addEventListener("timeupdate", () => {
  const live = player.context[player.idx]?.radio;
  if (live) {
    $("pp-fill").style.width = "100%";
    $("pp-time").textContent = "🔴 LIVE";
    if (window.MosaicMediaSession) MosaicMediaSession.tick(player.audio.currentTime);
    return;
  }
  const d = playerDuration();
  $("pp-fill").style.width = d ? `${(100 * player.audio.currentTime) / d}%` : "0%";
  $("pp-time").textContent = `${fmtDur(player.audio.currentTime)} / ${fmtDur(d)}`;
  if (window.MosaicMediaSession) MosaicMediaSession.tick(player.audio.currentTime);
  // Duration-aware recent confirm (spotifast L5): a play counts once it has
  // been heard for 30 s or half the track — not at play-start.
  const cur = player.context[player.idx];
  if (cur && !player.confirmSent && d > 0 && player.audio.currentTime >= Math.min(30, d / 2)) {
    player.confirmSent = true;
    api("/dl/recent/play", { method: "POST", body: JSON.stringify({ id: cur.id }) }).catch(() => {});
  }
});
$("pp-bar").addEventListener("click", (e) => {
  // A live stream has no seekable position.
  if (player.context[player.idx]?.radio) return;
  const r = $("pp-bar").getBoundingClientRect();
  const d = playerDuration();
  if (d) player.audio.currentTime = ((e.clientX - r.left) / r.width) * d;
});
// Transport routes to the active destination: the cast speakers while a track
// is cast, otherwise the local <audio>.
function isCasting() { return !!castState; }
function transportPlay() {
  if (isCasting()) { castCommand(castState.playing ? "pause" : "resume"); return; }
  if (!player.context.length) return toast("Kein Titel im Player", true);
  if (player.audio.paused) player.audio.play(); else player.audio.pause();
}
function transportStep(dir) {
  if (isCasting()) { castStep(dir); return; }
  if (dir > 0) playerNext(true); else playerPrev();
}
$("pp-play").addEventListener("click", transportPlay);
$("pp-next").addEventListener("click", () => transportStep(1));
$("pp-prev").addEventListener("click", () => transportStep(-1));
// Volume: -/+ step the active destination's level (local audio or the speaker).
const VOL_STEP = 0.1;
function currentVolume() {
  if (isCasting()) return castState.volume != null ? castState.volume : 0.6;
  return player.audio.volume != null ? player.audio.volume : 1;
}
function setVolume(v) {
  v = Math.max(0, Math.min(1, Math.round(v * 100) / 100));
  if (isCasting()) castCommand("volume", v);
  else { player.audio.volume = v; updatePlayerBar(); }
}
$("vol-down").addEventListener("click", () => setVolume(currentVolume() - VOL_STEP));
$("vol-up").addEventListener("click", () => setVolume(currentVolume() + VOL_STEP));
// The OS transport (media keys, lock screen, Android notification) flows
// back through the ADR 0172 bridge — a next from the OS is a manual change.
if (window.MosaicMediaSession) {
  MosaicMediaSession.on({
    play: () => { if (isCasting()) castCommand("resume"); else if (player.context.length) player.audio.play(); },
    pause: () => { if (isCasting()) castCommand("pause"); else player.audio.pause(); },
    nexttrack: () => transportStep(1),
    previoustrack: () => transportStep(-1),
    seekto: (t) => { if (!isCasting() && isFinite(player.audio.duration) && player.audio.duration > 0) player.audio.currentTime = t; },
    stop: () => { if (isCasting()) castCommand("stop"); else player.audio.pause(); },
  });
}
// Phones: tap the title / expand button for the full-screen player.
$("pp-expand").addEventListener("click", (e) => {
  e.stopPropagation();
  $("player").classList.toggle("full");
});
$("player-info").addEventListener("click", () => $("player").classList.toggle("full"));
$("pp-close").addEventListener("click", () => {
  // Collapse the full-screen player back to the persistent compact bar —
  // keep the transport controls reachable (don't pause or hide the player).
  $("player").classList.remove("full");
  syncPlayerH();
});

// ── Google Home cast (send a track to the speaker) ──────────────────────
// can_cast (from /dl/me) gates ALL cast UI: the row/card 📡 buttons (via the
// body.can-cast class) and the player's #pp-cast button + cast state. Without
// it, no /dl/cast* endpoint is ever called. The chosen target(s) persist in
// aria.castDevices (a pin list — multi-speaker; the old aria.castDevice single
// pin is migrated). castState is session-only (the backend has no "current
// cast" endpoint, so the player shows the cast target only after an explicit
// cast).
const CAST_STORE = "aria.castDevices";
const CAST_STORE_OLD = "aria.castDevice";
let canCast = false;
let castDevices = [];
try {
  const raw = localStorage.getItem(CAST_STORE) || localStorage.getItem(CAST_STORE_OLD) || "";
  if (raw) castDevices = raw.startsWith("[") ? JSON.parse(raw) : [raw];
  if (!Array.isArray(castDevices)) castDevices = [];
} catch (e) { castDevices = []; }
function saveCastDevices() {
  try { localStorage.setItem(CAST_STORE, JSON.stringify(castDevices)); } catch (e) {}
}
// Memorized cast-device list (user's explicit ask): the sheet renders from this
// instantly; the slow /dl/cast/devices (mDNS browse) runs only on refresh or when empty.
const CAST_CACHE = "aria.castDeviceCache";
let castDeviceCache = [];
try {
  const rawCache = localStorage.getItem(CAST_CACHE) || "";
  if (rawCache) castDeviceCache = JSON.parse(rawCache);
  if (!Array.isArray(castDeviceCache)) castDeviceCache = [];
  castDeviceCache = castDeviceCache.filter((d) => d && d.addr);
} catch (e) { castDeviceCache = []; }
function saveCastDeviceCache(devs) {
  castDeviceCache = (devs || []).filter((d) => d && d.addr);
  try { localStorage.setItem(CAST_CACHE, JSON.stringify(castDeviceCache)); } catch (e) {}
}
let castState = null; // {devices, names, playing, trackId, title}
let castPollTimer = null; // while casting, poll the speaker's position every 2 s

function setCanCast(v) {
  canCast = !!v;
  document.body.classList.toggle("can-cast", canCast);
  const b = $("pp-cast");
  if (b) b.classList.toggle("hidden", !canCast);
  if (!canCast) { castState = null; stopCastPoll(); }
  updatePlayerBar();
}

function updateCastBtn() {
  const b = $("pp-cast");
  if (!b) return;
  b.classList.toggle("on", castDevices.length > 0);
  b.title = castDevices.length
    ? "Ziele: " + castDevices.length + " Gerät(e) (tappen, um zu ändern)"
    : "Auf Google Home senden";
}
updateCastBtn();
updatePlayerBar();

// Now-playing file actions — the general rule that every surface showing a
// library track offers download/share (and add-to-playlist). The player bar and
// the desktop rail "Jetzt gerade" were the two surfaces missing them; both reuse
// the exact same handlers as the track rows (no duplicated download/share logic).
(function wireNowPlayingFileActions() {
  const now = () => currentPlayerTrack();
  const bind = (id, fn) => {
    const el = $(id);
    if (el) el.addEventListener("click", () => { const t = now(); if (t) fn(t); });
  };
  bind("pp-dl", downloadTrackFile);
  bind("pp-share", shareTrackFile);
  bind("pp-pladd", (t) => addTrackToPlaylist(t.id));
  bind("rail-dl", downloadTrackFile);
  bind("rail-share", shareTrackFile);
})();

// Keep --player-h (and --bottom-stack-h, now just the player since the old
// separate cast bar was folded into it) in sync so in-flow views (the ASK
// page) reserve space and don't run under the fixed bottom bar.
function syncPlayerH() {
  const p = $("player");
  const ph = p ? p.offsetHeight : 0;
  document.documentElement.style.setProperty("--player-h", ph + "px");
  document.documentElement.style.setProperty("--bottom-stack-h", ph + "px");
}
window.addEventListener("resize", syncPlayerH);
window.addEventListener("load", syncPlayerH);
if (typeof ResizeObserver !== "undefined") {
  new ResizeObserver(() => syncPlayerH()).observe($("player"));
}

// The single always-visible command bar. Reflects the active destination: the
// local track when playing in the app, or the cast target (📡 <speaker>) while
// casting; also drives the play/pause glyph and the volume readout.
function updatePlayerBar() {
  const p = $("player");
  if (!p) return;
  const casting = isCasting();
  const hasLocal = player.context.length > 0 && player.idx >= 0;
  p.classList.toggle("casting", casting);
  p.classList.toggle("idle", !casting && !hasLocal);
  if (casting) {
    $("player-title").textContent = castState.title || "?";
    const label = castState.names.length <= 2 ? castState.names.join(" + ") : castState.names.length + " Geräte";
    $("player-artist").textContent = "📡 " + label;
  } else if (hasLocal) {
    const cur = player.context[player.idx];
    $("player-title").textContent = cur.title;
    $("player-artist").textContent = cur.artist || "";
  } else {
    $("player-title").textContent = "Bereit";
    $("player-artist").textContent = "";
  }
  const playing = casting ? castState.playing : (hasLocal && !player.audio.paused);
  $("pp-play").textContent = playing ? "❚❚" : "▶";
  $("vol-val").textContent = String(Math.round(currentVolume() * 100));
  // File actions (download / share / add-to-playlist) apply only to a library
  // track — a radio channel (pushed with id:null), an offline-cache entry and a
  // free-sound stream have no file to hand to the device.
  const fileTrack = casting ? null : currentPlayerTrack();
  for (const id of ["pp-pladd", "pp-dl", "pp-share"]) $(id).classList.toggle("hidden", !fileTrack);
}

// The track the player is showing as a file-action payload ({id,title,artist}),
// or null when it has no library file to download/share. Radio is the tell: it
// is pushed with id:null; offline entries and sound streams carry no track id.
function currentPlayerTrack() {
  const cur = player.context?.[player.idx];
  if (cur && cur.id != null) return { id: cur.id, title: cur.title || "", artist: cur.artist || "" };
  return null;
}

// Cast a track (by id) to a speaker: ALWAYS opens the device picker so the
// user can (re)choose the room — the old bug was that a stored device made
// the picker unreachable.
// The speaker plays single tracks, so cast next/prev only works with a
// multi-track context. When a cast has no explicit context (a single track
// from a card/search/recent), use the track's ALBUM so advance can walk it.
function albumContextFor(trackId) {
  for (const c of library?.collections || []) {
    for (const a of c.artists || []) {
      for (const al of a.albums || []) {
        const i = (al.tracks || []).findIndex((t) => t.id === trackId);
        if (i >= 0) return { list: al.tracks, idx: i };
      }
    }
  }
  return null;
}
function castTrackId(id, title, context, idx) {
  if (!canCast) return;
  if (id == null) return toast("Kein Titel zum Senden", true);
  let ctx = context, i = idx;
  if (!ctx || !ctx.length) {
    const ac = albumContextFor(id);
    if (ac) { ctx = ac.list; i = ac.idx; }
  }
  openCastSheet({ id, title: title || "", context: ctx, idx: i });
}

// Playlist cards: the /dl/playlists summary has no items, so resolve the
// first playable track lazily (only when the user actually taps cast).
async function castPlaylistFirst(plId, title) {
  if (!canCast) return;
  try {
    const r = await api(`/dl/playlists/${plId}`);
    const items = (r.playlist?.items || []).filter(
      (it) => it.kind === "track" && it.track_id != null && it.playable !== false && !it.missing
    );
    const first = items[0];
    if (!first) return toast("Kein abspielbarer Titel in der Playlist", true);
    openCastSheet({
      id: first.track_id,
      title: first.title || title || "",
      context: items.map((it) => ({ id: it.track_id, title: it.title, artist: it.artist || "" })),
      idx: 0,
    });
  } catch (e) {
    toast("Cast: " + e.message, true);
  }
}

// ── channels (one-tap radio-style sources) ───────────────────────────────
// The list comes from GET /dl/channels; each channel resolves to a live
// stream or a queue (GET /dl/channels/{id}/queue). Tuning in adopts the
// channel's mode: artist mixes shuffle + loop, playlists/albums play in order.
let channels = [];
let tunedChannel = null;
const CH_GROUPS = [
  ["radio", "📻 Radio"],
  ["playlist", "≡ Playlists"],
  ["artist", "🎤 Interpreten"],
  ["album", "💿 Alben"],
];
const CH_ICONS = { radio: "📻", playlist: "≡", artist: "🎤", album: "💿" };

async function loadChannels() {
  const box = $("ch-groups");
  box.innerHTML = `<p class="muted">Kanäle werden geladen …</p>`;
  let r;
  try {
    r = await api("/dl/channels");
  } catch (e) {
    channels = [];
    box.innerHTML = `<p class="muted">Kanäle nicht geladen: ${esc(e.message)}</p>`;
    return;
  }
  channels = r.channels || [];
  renderChannels();
}

function renderChannels() {
  const box = $("ch-groups");
  const q = ($("ch-q").value || "").trim().toLowerCase();
  box.innerHTML = "";
  let total = 0;
  for (const [kind, label] of CH_GROUPS) {
    let list = channels.filter((c) => c.kind === kind);
    if (q) list = list.filter((c) => (c.name + " " + (c.sub || "")).toLowerCase().includes(q));
    if (!list.length) continue;
    total += list.length;
    const sec = document.createElement("section");
    sec.className = "ch-sec";
    sec.innerHTML = `<h2 class="ch-sec-title">${label} <span class="muted">${list.length}</span></h2>`;
    const rows = document.createElement("div");
    rows.className = "ch-list";
    list.forEach((ch) => rows.appendChild(chRow(ch, kind)));
    sec.appendChild(rows);
    box.appendChild(sec);
  }
  if (!total) box.innerHTML = `<p class="muted">${q ? "Kein Kanal gefunden." : "Keine Kanäle."}</p>`;
}

function chRow(ch, kind) {
  const row = document.createElement("button");
  row.className = "ch-row" + (tunedChannel === ch.id ? " on" : "");
  row.innerHTML =
    (ch.art_id
      ? `<img class="ch-art" src="/art/${ch.art_id}" alt="" loading="lazy">`
      : `<span class="ch-art ch-ph">${CH_ICONS[kind] || "♫"}</span>`) +
    `<span class="ch-main"><b class="ch-name">${esc(ch.name)}</b><span class="ch-sub">${esc(ch.sub || "")}</span></span>` +
    `<span class="ch-cast cast-btn" title="Auf Google Home senden">📡</span>`;
  row.addEventListener("click", (e) => {
    if (e.target.closest(".ch-cast")) castChannel(ch);
    else playChannel(ch);
  });
  return row;
}

function stopCastQuiet() {
  if (!castState) return;
  const st = castState;
  castState = null;
  stopCastPoll();
  updateCastBtn();
  api("/dl/cast/command", { method: "POST", body: JSON.stringify({ cmd: "stop", devices: st.devices }) }).catch(() => {});
}

async function playChannel(ch) {
  let r;
  try {
    r = await api(`/dl/channels/${encodeURIComponent(ch.id)}/queue`);
  } catch (e) {
    return toast("Kanal nicht geladen: " + e.message, true);
  }
  tunedChannel = ch.id;
  renderChannels();
  stopCastQuiet();
  if (r.kind === "radio") return tuneRadioLocal(r.url, r.name);
  const tracks = r.tracks || [];
  if (!tracks.length) return toast("Keine Titel in diesem Kanal", true);
  player.shuffle = !!r.shuffle;
  player.repeat = r.shuffle ? "context" : "off";
  syncTransportButtons();
  await playContext(tracks, 0);
}

async function tuneRadioLocal(url, name) {
  // Live stream: /dl/play only streams library files by id, so the <audio>
  // gets the URL directly (no context queue behind it).
  player.context = [{ id: null, title: name, artist: "Radio", radio: true }];
  player.idx = 0;
  player.shuffle = false;
  player.repeat = "off";
  player.order = null;
  syncTransportButtons();
  const artBox = $("player-art");
  artBox.classList.remove("has-art");
  artBox.textContent = "📻";
  try {
    msTrack({ title: name, artist: "Radio" });
    renderRail();
    player.audio.src = url;
    await player.audio.play();
  } catch (e) {
    toast("Radio läuft nicht an: " + e.message, true);
  }
  updatePlayerBar();
}

async function castChannel(ch) {
  if (!canCast) return;
  let r;
  try {
    r = await api(`/dl/channels/${encodeURIComponent(ch.id)}/queue`);
  } catch (e) {
    return toast("Kanal nicht geladen: " + e.message, true);
  }
  tunedChannel = ch.id;
  renderChannels();
  if (r.kind === "radio") {
    openCastSheet({ id: null, title: r.name, radio: { url: r.url, name: r.name }, context: [], idx: -1 });
    return;
  }
  const tracks = r.tracks || [];
  if (!tracks.length) return toast("Keine Titel in diesem Kanal", true);
  openCastSheet({ id: tracks[0].id, title: tracks[0].title, context: tracks, idx: 0 });
}
$("ch-q").addEventListener("input", renderChannels);

// The player's 📡 button: cast the current track (same picker flow); while
// casting it re-opens the picker on the cast context (change/stop target).
$("pp-cast").addEventListener("click", () => {
  if (isCasting()) {
    openCastSheet({ id: castState.trackId, title: castState.title, context: castState.context, idx: castState.idx });
    return;
  }
  const cur = player.context?.[player.idx];
  if (!cur) { toast("Kein Titel im Player", true); return; }
  castTrackId(cur.id, cur.title, player.context, player.idx);
});

// Cast a track to a set of speakers. devs = array of pins, names = array of
// labels aligned with devs. The backend casts to each in parallel and reports
// per-device results, so a partially failed cast still says how many landed.
async function castTo(devs, names, cur, context, idx) {
  try {
    const radio = !!cur.radio;
    const r = await api("/dl/cast", {
      method: "POST",
      body: JSON.stringify(radio ? { radio: cur.radio, devices: devs } : { track_id: cur.id, devices: devs }),
    });
    castDevices = devs.slice();
    saveCastDevices();
    updateCastBtn();
    // Avoid double playback: the speakers now play, so pause the browser.
    player.audio.pause();
    const ctx = radio ? [] : context && context.length ? context : [cur];
    const i = radio ? -1 : idx != null && idx >= 0 && idx < ctx.length ? idx : 0;
    castState = {
      devices: devs.slice(), names: names.slice(), playing: true, radio,
      trackId: cur.id ?? null, title: cur.title || "?",
      context: ctx, idx: i,
      order: !radio && player.shuffle ? shuffleFor(ctx, i) : null,
      volume: castState ? castState.volume : 0.6,
    };
    updatePlayerBar();
    startCastPoll();
    const okCount = r.results ? r.results.filter((x) => x.ok).length : devs.length;
    const label = names.length <= 2 ? names.join(" + ") : names.length + " Geräte";
    toast(okCount === devs.length
      ? "Auf " + label + " gespielt"
      : "Auf " + okCount + " von " + devs.length + " Geräten gespielt");
  } catch (e) {
    toast("Cast fehlgeschlagen: " + e.message, true);
  }
}

// While casting the browser audio is paused, so its timeupdate never fires —
// poll the speaker's position (media GET_STATUS) to drive the progress line.
async function pollCastStatus() {
  if (!castState) return stopCastPoll();
  try {
    const r = await api("/dl/cast/status", { method: "POST", body: JSON.stringify({ devices: castState.devices }) });
    if (!r || !r.ok || !r.status || !castState) return;
    const st = r.status;
    if (castState.radio) {
      castState.playing = st.player_state === "PLAYING";
      const fill = $("pp-fill");
      if (fill) fill.style.width = "100%";
      const t = $("pp-time");
      if (t) t.textContent = "🔴 LIVE";
      updatePlayerBar();
      return;
    }
    const cur = castState.context?.[castState.idx];
    const known = cur && cur.duration_ms ? cur.duration_ms / 1000 : 0;
    const dur = st.duration > 0 ? st.duration : known;
    const pos = st.current_time || 0;
    castState.playing = st.player_state === "PLAYING";
    const fill = $("pp-fill");
    if (fill) fill.style.width = dur ? `${Math.min(100, (100 * pos) / dur)}%` : "0%";
    const t = $("pp-time");
    if (t) t.textContent = `${fmtDur(pos)} / ${fmtDur(dur)}`;
    updatePlayerBar();
  } catch (e) {
    // speaker briefly unreachable — keep the timer, retry on the next tick
  }
}
function startCastPoll() {
  if (castPollTimer) return;
  pollCastStatus();
  castPollTimer = setInterval(pollCastStatus, 2000);
}
function stopCastPoll() {
  if (castPollTimer) { clearInterval(castPollTimer); castPollTimer = null; }
}

// Speaker transport: pause / resume / stop / volume target the SPEAKER (the
// stored device), not the local player.
async function castCommand(cmd, level) {
  if (!canCast || !castState) return;
  try {
    const body = { cmd, devices: castState.devices };
    if (level != null) body.level = level;
    await api("/dl/cast/command", { method: "POST", body: JSON.stringify(body) });
    if (cmd === "pause") castState.playing = false;
    else if (cmd === "resume") castState.playing = true;
    else if (cmd === "stop") { castState = null; stopCastPoll(); }
    else if (cmd === "volume" && level != null) castState.volume = level;
    updatePlayerBar();
  } catch (e) {
    toast("Cast: " + e.message, true);
  }
}
// Next/prev while casting re-cast the adjacent track of the cast context,
// honoring shuffle/repeat (the speaker plays single tracks, so "advance" is a
// re-cast, not a media-namespace next).
function shuffleFor(ctx, fromIdx) {
  const rest = [];
  for (let i = 0; i < ctx.length; i++) if (i !== fromIdx) rest.push(i);
  for (let i = rest.length - 1; i > 0; i--) {
    const j = Math.floor(Math.random() * (i + 1));
    [rest[i], rest[j]] = [rest[j], rest[i]];
  }
  return [fromIdx, ...rest];
}
function castStepIndex(dir) {
  const ctx = castState.context, n = ctx.length;
  if (n === 0) return -1;
  if (n === 1) return player.repeat === "track" ? 0 : -1;
  if (dir > 0) {
    if (player.shuffle && castState.order) {
      const p = castState.order.indexOf(castState.idx);
      if (p >= 0 && p < n - 1) return castState.order[p + 1];
      if (player.repeat === "context") { castState.order = shuffleFor(ctx, castState.idx); return castState.order[0]; }
      return -1;
    }
    return castState.idx < n - 1 ? castState.idx + 1 : (player.repeat === "context" ? 0 : -1);
  }
  if (player.shuffle && castState.order) {
    const p = castState.order.indexOf(castState.idx);
    if (p > 0) return castState.order[p - 1];
    return player.repeat === "context" ? castState.order[n - 1] : 0;
  }
  return castState.idx > 0 ? castState.idx - 1 : (player.repeat === "context" ? n - 1 : 0);
}
async function castStep(dir) {
  if (castState?.radio) return toast("Radio: kein Nächstes oder Voriges", true);
  if (dir > 0) leaveRepeatOne();
  const idx = castStepIndex(dir);
  if (idx < 0) { toast("Kein weiteres Lied in diesem Kontext", true); return; }
  const t = castState.context[idx];
  if (!t || t.id == null) { toast("Kein abspielbares Lied", true); return; }
  castState.idx = idx;
  await castTo(castState.devices, castState.names, t, castState.context, idx);
}

function closeCastSheet() { $("cast-sheet").classList.add("hidden"); }
let castSheetCur = null; // the {id, title} of the track being cast
async function openCastSheet(cur) {
  const sheet = $("cast-sheet");
  const send = $("cast-sheet-send");
  const refresh = $("cast-sheet-refresh");
  castSheetCur = cur;
  if (send) { send.disabled = true; send.textContent = "Senden"; }
  const stopBtn = $("cast-sheet-stop");
  if (stopBtn) {
    stopBtn.classList.toggle("hidden", !castState);
    stopBtn.onclick = () => { castCommand("stop"); closeCastSheet(); };
  }
  document.querySelectorAll("#cast-sheet [data-close]").forEach((b) => (b.onclick = closeCastSheet));
  if (refresh) refresh.onclick = () => loadCastDevices(true);
  sheet.classList.remove("hidden");
  if (castDeviceCache.length) renderCastSheet(castDeviceCache, "");
  else await loadCastDevices(false);
}

async function loadCastDevices(manual) {
  const hint = $("cast-sheet-hint");
  hint.textContent = "Geräte werden gesucht …";
  let d;
  try {
    d = await api("/dl/cast/devices");
  } catch (e) {
    hint.textContent = "Fehler: " + e.message;
    return;
  }
  const devs = (d.devices || []).filter((x) => x && x.addr);
  if (!devs.length) {
    saveCastDeviceCache([]);
    hint.textContent =
      (d.note || "Kein Google Home Gerät gefunden.") +
      " — im Adapter [cast].enabled aktivieren und (ohne mDNS über das Pod-Netz) ARIA_CAST_DEVICE festpinnen.";
    return;
  }
  saveCastDeviceCache(devs);
  renderCastSheet(devs, manual ? "Aktualisiert." : "");
}

function renderCastSheet(devs, hint) {
  const list = $("cast-sheet-list");
  const hintEl = $("cast-sheet-hint");
  const send = $("cast-sheet-send");
  list.innerHTML = "";
  hintEl.textContent = hint || "";
  const selected = new Set(castDevices); // pre-select the last cast targets
  const refreshSend = () => {
    if (!send) return;
    send.textContent = selected.size ? "Senden (" + selected.size + ")" : "Senden";
    send.disabled = selected.size === 0;
  };
  devs.forEach((dev) => {
    const isSel = selected.has(dev.addr);
    const row = document.createElement("button");
    row.className = "sheet-row cast-check" + (isSel ? " sel" : "");
    const box = document.createElement("span");
    box.className = "cast-box";
    box.textContent = isSel ? "✓" : "";
    const name = document.createElement("span");
    name.className = "cast-name";
    name.textContent = dev.friendly || dev.name || dev.addr;
    const sub = document.createElement("span");
    sub.className = "sheet-row-n muted";
    sub.textContent = dev.model ? dev.model + " · " + dev.addr : dev.addr;
    row.appendChild(box);
    row.appendChild(name);
    row.appendChild(sub);
    row.onclick = () => {
      const now = !selected.has(dev.addr);
      if (now) selected.add(dev.addr); else selected.delete(dev.addr);
      row.classList.toggle("sel", now);
      box.textContent = now ? "✓" : "";
      refreshSend();
    };
    list.appendChild(row);
  });
  refreshSend();
  if (send) send.onclick = () => {
    const chosen = devs.filter((x) => selected.has(x.addr));
    const pins = chosen.map((x) => x.addr);
    const names = chosen.map((x) => x.friendly || x.name || x.addr);
    closeCastSheet();
    castTo(pins, names, castSheetCur, castSheetCur.context, castSheetCur.idx);
  };
}

// ── reorganizer (layout moves, dedupe, LLM catalog suggestions) ─────────

let reorgState = { plan: null, suggestions: [], accepted: new Set() };

// The layout the user checks in the Organizer (fixed order: artist →
// album → language → genre — artist-first, the language level no longer
// leads). No box = keep the current layout (report only). "Lose Titel
// bündeln" appends the loose flag (one-track albums collapse into a
// per-artist folder; junk artist names share "Unsortiert").
function reorgLayoutSpec() {
  const dims = [
    $("ro-artist").checked ? "artist" : null,
    $("ro-album").checked ? "album" : null,
    $("ro-lang").checked ? "language" : null,
    $("ro-genre").checked ? "genre" : null,
  ].filter(Boolean);
  if (!dims.length) return "keep";
  if ($("ro-loose").checked) dims.push("loose");
  return dims.join("-");
}

async function loadReorgCollections() {
  const sel = $("reorg-collection");
  if (sel.options.length) return;
  sel.innerHTML = collections.map((c) => `<option>${esc(c)}</option>`).join("");
}

async function doReorgPlan() {
  await loadReorgCollections();
  const col = $("reorg-collection").value;
  if (!col) return toast("Keine Sammlung konfiguriert", true);
  const box = $("reorg-summary");
  box.textContent = "Plane …";
  let r;
  try {
    r = await api(`/dl/reorg/plan?layout=${encodeURIComponent(reorgLayoutSpec())}&collection=${encodeURIComponent(col)}`);
  } catch (e) {
    box.textContent = "";
    return toast(e.message, true);
  }
  const p = (r.plans || [])[0];
  if (!p) return (box.textContent = "Keine Sammlung gefunden.");
  reorgState.plan = p;
  reorgState.suggestions = [];
  reorgState.accepted.clear();
  const gb = p.move_bytes / 1048576;
  box.textContent =
    `${p.kind} · Layout ${p.layout} · ${p.moves.length} Verschiebungen (${gb.toFixed(1)} MB) · ` +
    `${p.duplicates.length} Duplikat-Gruppen` +
    (p.tag_stats ? ` · Katalog: ${p.tag_stats.total} Titel, ${p.tag_stats.missing_language} ohne Sprache, ${p.tag_stats.missing_genre} ohne Genre, ${p.tag_stats.mojibake} verdächtige Zeichensätze` : "");
  const moves = $("reorg-moves");
  moves.innerHTML = p.moves.length
    ? p.moves
        .map(
          (m) => `
      <div class="pl-row">
        <span class="t-no"></span>
        <span class="t-title" title="${esc(m.from)} → ${esc(m.to)}">${esc(m.title)}</span>
        <span class="t-meta muted">${esc(m.from)} → <b>${esc(m.to)}</b> · ${esc(m.reason)}</span>
        <span class="t-dur"></span><span class="t-actions">${trackFileButtons({ id: m.track_id, title: m.title, artist: m.artist })}</span>
      </div>`
        )
        .join("")
    : `<p class="muted">Alles ist schon im Ziellayout.</p>`;
  $("reorg-apply").classList.toggle("hidden", p.moves.length === 0 || isReadOnly());
  renderDupes(p.duplicates);
  const passList = reorgPassList();
  $("reorg-amb-count").textContent = passList.length
    ? `${passList.length} Titel brauchen Katalogarbeit (Künstler/Album/Sprache/Genre) — LLM-Vorschläge:`
    : "Katalog sieht vollständig aus.";
  $("reorg-suggest").disabled = passList.length === 0 || isReadOnly();
  $("reorg-suggests").innerHTML = "";
  $("reorg-apply-suggest").classList.add("hidden");
}

// The LLM metadata pass: every track that is ambiguous OR still lacks
// language/genre (the two new layout dimensions).
function reorgPassList() {
  const p = reorgState.plan;
  if (!p) return [];
  const ambIds = new Set((p.ambiguous || []).map((a) => a.track_id));
  return (p.tracks || [])
    .filter((t) => ambIds.has(t.id) || !(t.language || "").trim() || !(t.genre || "").trim())
    .map((t, i) => ({
      index: i,
      track_id: t.id,
      title: t.title,
      artist: t.artist,
      album: t.album,
      genre: t.genre,
      language: t.language,
      collection: p.collection,
      kind: "music",
      file: t.file,
    }));
}

function renderDupes(groups) {
  const box = $("reorg-dupes");
  if (!groups.length) {
    box.innerHTML = `<p class="muted">Keine Duplikate.</p>`;
    return;
  }
  box.innerHTML = groups
    .map(
      (g, gi) => `
    <div class="dupe-group">
      <div class="muted" title="Fingerprint ${g.fingerprint}">Gruppe ${gi + 1} — ${g.tracks.length} identische Dateien:</div>
      ${g.tracks
        .map(
          (t, i) => `
        <div class="pl-row">
          <span class="t-no"><input type="radio" name="keep-${gi}" value="${t.track_id}" ${i === 0 ? "checked" : ""} title="Diese behalten"></span>
          <span class="t-title">${esc(t.title)}</span>
          <span class="t-meta muted">${esc(t.artist)} · ${esc(t.path)}${i === 0 ? " · <b>behalten</b>" : ""}</span>
          <span class="t-dur"></span>
          <span class="t-actions">${trackFileButtons({ id: t.track_id, title: t.title, artist: t.artist })}<button class="act danger" data-dupe-del="${gi}" data-remove="${t.track_id}" title="Diese entfernen (mit den übrigen)">✕</button></span>
        </div>`
        )
        .join("")}
      <div class="row dup-actions"><button class="ghost danger" data-dupe-apply="${gi}">Duplikate dieser Gruppe entfernen</button></div>
    </div>`
    )
    .join("");
}

$("reorg-dupes").addEventListener("click", async (e) => {
  const b = e.target.closest("button[data-dupe-apply]");
  if (!b) return;
  const gi = Number(b.dataset.dupeApply);
  const g = reorgState.plan?.duplicates[gi];
  if (!g) return;
  const keep = document.querySelector(`input[name="keep-${gi}"]:checked`);
  if (!keep) return toast("Keine Datei als „behalten“ gewählt", true);
  const remove = g.tracks.filter((t) => String(t.track_id) !== keep.value).map((t) => t.track_id);
  if (!remove.length) return;
  if (!confirm(`${remove.length} Datei(en) löschen? (Inhaltlich identisch mit „${g.tracks.find((t) => String(t.track_id) === keep.value)?.title}“)`)) return;
  try {
    const r = await api("/dl/reorg/dedupe", { method: "POST", body: JSON.stringify({ keep_id: Number(keep.value), remove_ids: remove }) });
    toast(`${r.removed} entfernt${r.reindex ? ", Reindex gestartet" : ""}`);
    await doReorgPlan();
    loadLibrary();
  } catch (err) {
    toast(err.message, true);
  }
});

$("reorg-plan").addEventListener("click", doReorgPlan);

// One-click organize: plan + apply without the preview gate (the owner
// asked to "reorder without asking"). Same moves, same id-stability; the
// Vorschau path stays available for a dry run.
$("reorg-auto").addEventListener("click", async () => {
  if (isReadOnly()) return toast("Nur Lesezugriff — Organisieren ist admin-only", true);
  await loadReorgCollections();
  const col = $("reorg-collection").value;
  if (!col) return toast("Keine Sammlung konfiguriert", true);
  const spec = reorgLayoutSpec();
  if (spec === "keep") return toast("Mind. eine Ebene ankreuzen (z. B. Künstler + Album)", true);
  const btn = $("reorg-auto");
  btn.disabled = true;
  const box = $("reorg-summary");
  try {
    box.textContent = "Plane …";
    const pr = await api(`/dl/reorg/plan?layout=${encodeURIComponent(spec)}&collection=${encodeURIComponent(col)}`);
    const p = (pr.plans || [])[0];
    if (!p) return (box.textContent = "Keine Sammlung gefunden.");
    reorgState.plan = p;
    reorgState.suggestions = [];
    reorgState.accepted.clear();
    if (!p.moves.length) {
      box.textContent = `Layout ${p.layout}: alles ist schon im Ziellayout. · ${p.duplicates.length} Duplikat-Gruppen`;
      renderDupes(p.duplicates);
      $("reorg-moves").innerHTML = `<p class="muted">Alles ist schon im Ziellayout.</p>`;
      return;
    }
    box.textContent = `Verschiebe ${p.moves.length} Dateien (${(p.move_bytes / 1048576).toFixed(1)} MB) …`;
    const r = await api("/dl/reorg/apply", {
      method: "POST",
      body: JSON.stringify({ layout: spec, collection: col }),
    });
    if (r.ok) {
      box.textContent =
        `Layout ${p.layout}: ${r.moved} Dateien verschoben (${((r.bytes || 0) / 1048576).toFixed(1)} MB)` +
        (r.failed?.length ? ` · ${r.failed.length} fehlgeschlagen` : "") +
        (r.reindex ? " · Reindex gestartet" : "");
      toast(`${r.moved} Dateien neu sortiert${r.failed?.length ? ` · ${r.failed.length} fehlgeschlagen` : ""}`);
      if (r.failed?.length) console.warn(r.failed);
    } else {
      box.textContent = "";
      toast(r.error || "Organisieren fehlgeschlagen", true);
    }
    await doReorgPlan();
    loadLibrary();
  } catch (err) {
    box.textContent = "";
    toast(err.message, true);
  } finally {
    btn.disabled = false;
  }
});

$("reorg-apply").addEventListener("click", async () => {
  const p = reorgState.plan;
  if (!p?.moves.length) return;
  if (!confirm(`${p.moves.length} Dateien verschieben (${(p.move_bytes / 1048576).toFixed(1)} MB)? IDs und Einbettungen bleiben erhalten.`)) return;
  $("reorg-apply").disabled = true;
  try {
    const r = await api("/dl/reorg/apply", {
      method: "POST",
      body: JSON.stringify({ layout: reorgLayoutSpec(), collection: $("reorg-collection").value }),
    });
    toast(`${r.moved} verschoben${r.failed?.length ? ` · ${r.failed.length} fehlgeschlagen` : ""}${r.reindex ? ", Reindex gestartet" : ""}`);
    if (r.failed?.length) console.warn(r.failed);
    await doReorgPlan();
    loadLibrary();
  } catch (err) {
    toast(err.message, true);
  } finally {
    $("reorg-apply").disabled = false;
  }
});

$("reorg-suggest").addEventListener("click", async () => {
  const passList = reorgPassList();
  if (!passList.length) return;
  $("reorg-suggest").disabled = true;
  $("reorg-amb-count").textContent = `LLM liest ${passList.length} Titel ein (OpenRouter) …`;
  try {
    const r = await api("/dl/reorg/suggest", { method: "POST", body: JSON.stringify({ tracks: passList }) });
    reorgState.suggestions = r.suggestions || [];
    reorgState.accepted = new Set();
    renderSuggestions();
  } catch (err) {
    $("reorg-amb-count").textContent = `${passList.length} Titel brauchen Katalogarbeit.`;
    toast(err.message, true);
  } finally {
    $("reorg-suggest").disabled = isReadOnly();
  }
});

function renderSuggestions() {
  const passList = reorgPassList();
  const box = $("reorg-suggests");
  if (!reorgState.suggestions.length) {
    box.innerHTML = `<p class="muted">Keine Vorschläge erhalten.</p>`;
    $("reorg-apply-suggest").classList.add("hidden");
    return;
  }
  box.innerHTML = reorgState.suggestions
    .map((sg) => {
      const t = passList.find((a) => a.track_id === sg.track_id) || passList[sg.index] || passList.find((a) => a.index === sg.index) || {};
      const show = (k) => (sg[k] ? `<b>${esc(sg[k])}</b>` : `<span class="muted">${esc(t[k] || "—")}</span>`);
      return `
    <div class="pl-row">
      <span class="t-no"><input type="checkbox" data-sugg-acc="${sg.index}" data-sugg-id="${esc(t.track_id ?? "")}" title="Übernehmen"></span>
      <span class="t-title">${esc(t.title || sg.title || "?")}</span>
      <span class="t-meta muted">Künstler: ${show("artist")} · Album: ${show("album")} · Sprache: ${show("language")} · Genre: ${show("genre")}${sg.reason ? ` · <i>${esc(sg.reason)}</i>` : ""}</span>
      <span class="t-dur"></span><span class="t-actions">${trackFileButtons({ id: t.track_id, title: t.title || sg.title, artist: t.artist })}</span>
    </div>`;
    }).join("");
  $("reorg-apply-suggest").classList.toggle("hidden", isReadOnly());
}

document.addEventListener("change", (e) => {
  const c = e.target.closest("input[data-sugg-acc]");
  if (!c) return;
  const i = c.dataset.suggAcc;
  if (c.checked) reorgState.accepted.add(i);
  else reorgState.accepted.delete(i);
});

$("reorg-apply-suggest").addEventListener("click", async () => {
  if (!reorgState.accepted.size) return toast("Nichts akzeptiert (Häkchen setzen)", true);
  const passList = reorgPassList();
  const items = [...reorgState.accepted]
    .map((i) => {
      const sg = reorgState.suggestions.find((s) => String(s.index) === String(i));
      const t = passList[Number(i)] || passList.find((a) => String(a.index) === String(i));
      if (!sg || !t) return null;
      // [track_id, title, artist, album, genre, language] — empty string =
      // leave the field untouched (the old value stays).
      return [
        t.track_id,
        sg.title || t.title || "",
        sg.artist ?? "",
        sg.album ?? "",
        sg.genre ?? "",
        sg.language ?? "",
      ];
    })
    .filter(Boolean);
  if (!items.length) return;
  if (!confirm(`${items.length} Titel neu tagen? (schreibt ID3-Tags: Titel, Künstler, Album, Genre, Sprache — dann Rescan + Reindex)`)) return;
  try {
    const r = await api("/dl/reorg/apply-tags", { method: "POST", body: JSON.stringify({ items }) });
    toast(`${r.tagged} getaggt${r.reindex ? ", Reindex gestartet" : ""}`);
    reorgState.accepted.clear();
    renderSuggestions();
    doReorgPlan();
    loadLibrary();
  } catch (err) {
    toast(err.message, true);
  }
});

// ── recent (per-user) ────────────────────────────────────────────────────

async function loadRecent() {
  const box = $("recent-list");
  let r;
  try {
    r = await api("/dl/recent");
  } catch {
    return;
  }
  const items = r.items || [];
  if (!items.length) {
    box.innerHTML = `<p class="muted">Noch nichts für dich — abgespielte Titel und Downloads erscheinen hier.</p>`;
    return;
  }
  box.innerHTML = items
    .map(
      (e) => `
    <div class="pl-row">
      <span class="t-no">${e.kind === "download" ? "⬇" : ""}</span>
      <span class="t-title">${esc(e.title)}</span>
      <span class="t-meta muted">${esc(e.artist || "")} · ${esc(e.at || "")}</span>
      <span class="t-dur"></span>
      <span class="t-actions">${e.track_id != null ? `<button class="act" data-recent-play="${e.track_id}" title="Nochmal abspielen">▶</button><button class="act cast-btn" data-act="cast" data-id="${e.track_id}" data-title="${esc(e.title)}" title="Auf Google Home senden">📡</button>${trackFileButtons({ id: e.track_id, title: e.title, artist: e.artist })}` : ""}</span>
    </div>`
    )
    .join("");
}

document.addEventListener("click", (e) => {
  const b = e.target.closest("button[data-recent-play]");
  if (b) playTrackId(Number(b.dataset.recentPlay));
});

function isReadOnly() {
  return window.__me && window.__me.role !== "admin";
}

// ── offline (device cache, the mosaic offline.js helper) ────────────────

let offlineList = JSON.parse(localStorage.getItem("aria-offline") || "[]");

function fmtSize(bytes) {
  if (bytes == null) return "–";
  const mb = bytes / 1048576;
  return mb >= 1 ? mb.toFixed(1) + " MB" : Math.max(1, Math.ceil(bytes / 1024)) + " KB";
}

function offlineBadge() {
  toolsOfflineCount = offlineList.length;
  setBadgeCount($("offline-count"), offlineList.length);
  updateToolsCount();
}

function persistOffline() {
  localStorage.setItem("aria-offline", JSON.stringify(offlineList));
  offlineBadge();
}

async function renderOffline() {
  const box = $("offline-list");
  offlineBadge();
  if (!offlineList.length) {
    $("offline-total").textContent = "";
    box.innerHTML = `<p class="muted">Nichts gespeichert — in der Bibliothek per ⤓ wählen (Titel oder „Album offline“).</p>`;
    return;
  }
  const total = offlineList.reduce((s, e) => s + (e.size || 0), 0);
  $("offline-total").textContent = `${offlineList.length} Dateien · ${fmtSize(total)} auf diesem Gerät`;
  box.innerHTML = offlineList
    .map(
      (e, i) => `
    <div class="pl-row">
      <span class="t-no"></span>
      <span class="t-title" title="${esc(e.path)}">${esc(e.title || e.path)}</span>
      <span class="t-meta muted">${e.artist ? esc(e.artist) + " · " : ""}${fmtSize(e.size)}${e.missing ? " · nicht mehr im Cache" : ""}</span>
      <span class="t-actions">
        ${e.missing ? "" : `<button class="act" data-off="play" data-i="${i}" title="Abspielen (offline)">▶</button>`}
        <button class="act" data-off="re" data-i="${i}" title="Erneut herunterladen">⭳</button>
        <button class="act danger" data-off="del" data-i="${i}" title="Entfernen">✕</button>
      </span>
    </div>`
    )
    .join("");
}

// Resolve the size of a catalog file (the download loop needs it).
async function catalogSize(path) {
  const c = await MosaicOffline.catalog();
  const f = (c.files || []).find((x) => x.path === path);
  return f ? f.size : null;
}

async function saveOffline(entry) {
  if (offlineList.some((e) => e.path === entry.path)) return toast("Bereits gespeichert", true);
  let size = null;
  try {
    size = await catalogSize(entry.path);
  } catch (e) {
    toast(`Katalog: ${e.message}`, true);
    return;
  }
  if (size == null) return toast(`Datei nicht im Offline-Katalog: ${entry.path}`, true);
  entry.size = size;
  offlineList.push(entry);
  persistOffline();
  renderOffline();
  try {
    let last = 0;
    await MosaicOffline.download(entry.path, size, (p) => {
      if (p - last >= 0.2 || p >= 1) {
        last = p;
        toast(`Speichere „${entry.title}“ … ${Math.round(p * 100)}%`);
      }
    });
    toast(`„${entry.title}“ ist offline verfügbar`);
  } catch (e) {
    offlineList = offlineList.filter((x) => x.path !== entry.path);
    persistOffline();
    renderOffline();
    toast(`Speichern fehlgeschlagen: ${e.message}`, true);
  }
}

async function saveOfflineAlbum(tracks) {
  const todo = tracks.filter(
    (t) => t.rel_path && !offlineList.some((e) => e.path === t.rel_path)
  );
  if (!todo.length) return toast("Album ist bereits komplett offline", true);
  toast(`Speichere ${todo.length} Titel von „${tracks[0].album}“ offline …`);
  let failed = 0;
  for (const t of todo) {
    try {
      const size = await catalogSize(t.rel_path);
      if (size == null) {
        failed += 1;
        continue;
      }
      offlineList.push({ path: t.rel_path, title: t.title, artist: t.artist, album: t.album, size });
      persistOffline();
      await MosaicOffline.download(t.rel_path, size, null);
      renderOffline();
    } catch {
      offlineList = offlineList.filter((x) => x.path !== t.rel_path);
      persistOffline();
      failed += 1;
    }
  }
  renderOffline();
  toast(failed ? `Album offline: ${todo.length - failed}/${todo.length} (${failed} fehlgeschlagen)` : `Album „${tracks[0].album}“ ist offline verfügbar`, failed > 0);
}

document.addEventListener("click", async (e) => {
  const b = e.target.closest("button[data-off]");
  if (!b) return;
  const i = Number(b.dataset.i);
  const entry = offlineList[i];
  if (!entry) return;
  if (b.dataset.off === "del") {
    MosaicOffline.remove(entry.path).catch(() => {});
    offlineList.splice(i, 1);
    persistOffline();
    renderOffline();
  } else if (b.dataset.off === "re") {
    offlineList = offlineList.filter((x) => x.path !== entry.path);
    persistOffline();
    renderOffline();
    saveOffline(entry);
  } else if (b.dataset.off === "play") {
    const list = offlineList.map((x) => ({ path: x.path, title: x.title || x.path, artist: x.artist || "" }));
    const idx = list.findIndex((x) => x.path === entry.path);
    playContext(list, Math.max(0, idx));
  }
});

$("offline-verify").addEventListener("click", async () => {
  for (const e of offlineList) e.missing = !(await MosaicOffline.isCached(e.path));
  renderOffline();
  const n = offlineList.filter((e) => e.missing).length;
  toast(n ? `${n} Dateien nicht (mehr) im Cache` : "Alles im Cache");
});

// ── offline mode (PWA: the SW serves the shell + last JSON catalog) ──────
// navigator.onLine tracks the device's connection; the SW makes the app
// survive it. Server-bound controls (downloads, enrichment, organizer
// writes) are disabled while offline.

const OFFLINE_TOOLS = [
  "src-search", "enrich-scan", "reorg-plan", "reorg-suggest", "pl-download-all", "yt-add",
];

function setOfflineMode(off) {
  $("offline-banner").classList.toggle("hidden", !off);
  document.body.classList.toggle("offline-mode", off);
  for (const id of OFFLINE_TOOLS) {
    const el = $(id);
    if (el) el.disabled = off;
  }
}

window.addEventListener("online", () => {
  setOfflineMode(false);
  toast("Wieder online");
});
window.addEventListener("offline", () => setOfflineMode(true));

// ── auth ──────────────────────────────────────────────────────────────────

// The part's card labels (the part ships English defaults — the app is German).
const LOGIN_STRINGS = {
  signIn: "Anmelden",
  expired: "Sitzung abgelaufen. Bitte erneut anmelden.",
  username: "Benutzername",
  password: "Passwort",
  usePassword: "Mit Passwort anmelden",
  passkey: "Mit Passkey anmelden",
  pkNeedUser: "Zuerst Benutzernamen eingeben",
  google: "Mit Google anmelden",
  minLen: "Das neue Passwort muss mindestens 4 Zeichen lang sein.",
  changed: "Passwort geändert.",
  changeFailed: "Ändern fehlgeschlagen: ",
  passkeyAdded: "Passkey registriert — beim nächsten Login „Mit Passkey anmelden“.",
  passkeyError: "Passkey: ",
};

async function boot() {
  // One-time migration (pre-ADR-0174 sessions lived under "ariatoken").
  try {
    const old = localStorage.getItem("ariatoken");
    if (old && !localStorage.getItem("mosaic_token")) {
      localStorage.setItem("mosaic_token", old);
      localStorage.removeItem("ariatoken");
    }
  } catch (e) {}
  // The brain session is the part's (ADR 0174): stored token first, then the
  // /api/auth/me cookie bridge; offline a stored token stays trusted; a 401
  // clears it + flags the expired banner on the card.
  await MosaicLogin.boot();
  let me;
  let netDown = false;
  try {
    me = await api("/dl/me");
  } catch (e) {
    // A TypeError (or a fetch-level failure) means the SERVER is
    // unreachable — different from a 401 (server fine, not logged in).
    netDown = e instanceof TypeError || /fetch|network|failed to fetch/i.test(String(e && e.message || ""));
    me = { ok: false };
  }
  if (!me.ok) {
    // The shared card (the same one the bible app mounts): aria strings +
    // the adapter handoff after ANY successful method (the ASK surface and
    // the native shell have no browser cookie — /dl/login carries the JWT
    // server-side). Success ends in a full reload (the part).
    const ov = MosaicLogin.mount($("login"), {
      strings: LOGIN_STRINGS,
      afterLogin: async (s) => {
        await api("/dl/login", { method: "POST", body: JSON.stringify({ token: s.token }) });
      },
    });
    if (netDown) {
      // The SW may still serve a CACHED /dl/me on the next load; until
      // then: explain that login needs one online visit.
      setOfflineMode(true);
      const note = document.createElement("p");
      note.className = "login-netdown";
      note.textContent =
        "Keine Verbindung zum Server. Einmalig online anmelden — danach öffnet die App auch offline (mit letztem Stand + gespeicherten Titeln).";
      ov.querySelector(".login-card").after(note);
    }
    return;
  }
  setOfflineMode(!navigator.onLine);
  const u = me.user || {};
  window.__me = u;
  setCanCast(u.can_cast);
  // The admin nav item is admin-only (the view itself is guarded in showView).
  $("nav-admin-item").classList.toggle("hidden", u.role !== "admin");
  const isSso = u.provider === "google" || String(u.user || "").startsWith("google:");
  const who = u.name || u.user || "?";
  // The tenant dim is the app's GROUP (the household) — one for a long
  // time; the user dim is personal (playlists, recent). For SSO subjects
  // the user dim IS the sign-in email (realm_from).
  $("acc-name").textContent = who;
  $("acc-name").title = `Angemeldet als ${u.user} (${u.role || "?"}) — Gruppe ${u.tenant || "?"}${isSso ? " · Google" : ""}`;
  $("acc-sub").textContent = [u.role || "", u.tenant ? `Gruppe ${u.tenant}` : "", isSso ? "Google" : ""].filter(Boolean).join(" · ");
  $("acc-avatar").textContent = (who || "?").trim().charAt(0).toUpperCase();
  $("logout").classList.remove("hidden");
  // Self-service + passkey registration are LOCAL-account features (the
  // brain fails closed for SSO principals, which have no local record).
  $("acc-pw").classList.toggle("hidden", isSso);
  $("acc-passkey").classList.toggle("hidden", isSso);

  loadCollections();
  loadLibrary();
  loadPlaylists();
  refreshCookiesBadge();
  refreshCookiesStatus();
  const q0 = await api("/dl/queue").catch(() => ({ items: [] }));
  renderQueue(q0.items || []);
  renderOffline();
  startQueuePolling();
  refreshEnrichBadge();
  askWire();
  updateSyncBadge();
  flushSynclog(); // replay the offline write queue (the ADR 0179 pattern)
}

// ── SSO + passkeys ─ the MosaicLogin part (ADR 0174, /login.js) owns all of
// it now: the Google navigation, the password form, the WebAuthn
// authenticate begin/finish (b64url + response shaping), the cookie bridge
// and the full reload after success. The app only mounts it (boot) and
// hands the token to the adapter (afterLogin).
// Passkey registration (session required; the brain binds it to the IAM
// user behind the session — local accounts only). The part owns the
// WebAuthn create + finish (and its toasts).
$("acc-passkey").addEventListener("click", () => MosaicLogin.registerPasskey());

// Self-service password change (local accounts only — the brain fails closed
// for SSO principals with a named error).
function openPwSheet() {
  $("pw-error").textContent = "";
  $("pw-old").value = "";
  $("pw-new").value = "";
  $("pw-sheet").classList.remove("hidden");
  $("pw-old").focus();
}
function closePwSheet() {
  $("pw-sheet").classList.add("hidden");
}
$("acc-pw").addEventListener("click", openPwSheet);
document.querySelectorAll("#pw-sheet [data-close]").forEach((b) => (b.onclick = closePwSheet));
$("pw-form").addEventListener("submit", async (e) => {
  e.preventDefault();
  $("pw-error").textContent = "";
  const ok = await MosaicLogin.changePassword($("pw-old").value, $("pw-new").value);
  if (ok) {
    closePwSheet();
  } else {
    $("pw-error").textContent = "Passwort ändern fehlgeschlagen (siehe Hinweis).";
  }
});

// Sign-out: the adapter session first, then the part (it clears the stored
// token AND fires /auth/logout as a fetch so the browser applies the
// Set-Cookie deletion — clearing only client state would auto-re-login on
// the next /dl/me cookie bridge).
$("logout").addEventListener("click", async () => {
  await api("/dl/logout", { method: "POST" }).catch(() => {});
  MosaicLogin.logout();
});

// ── views (☰ nav sheet: Medien · Suche · Playlists · Fragen · Werkzeuge) ──
//
// Few, purpose-based sections (Spotify/Plex style): "Medien" is the whole
// listening surface (home cards + library drill-down + album), "Werkzeuge"
// gathers downloads, offline, enrichment, organizer, sounds, YT-login.

let currentView = "home";
let currentTool = "queue";

// ── views as absolute endpoints (ADR 0175: app.spa_routes) ─────────────
// Every view is a real URL: deep links + refresh land on it (the server
// serves the shell), back/forward walk the views (the MosaicRouter part),
// and the SSO login returns to the current view (next=<path>).
const VIEW_PATHS = { home: "/", channels: "/channels", search: "/search", playlists: "/playlists", ask: "/ask", tools: "/tools", admin: "/admin" };
MosaicRouter.on("/", () => showView("home"));
MosaicRouter.on("/channels", () => showView("channels"));
MosaicRouter.on("/search", () => showView("search"));
MosaicRouter.on("/playlists", () => showView("playlists"));
MosaicRouter.on("/ask", () => showView("ask"));
MosaicRouter.on("/tools", () => showView("tools"));
MosaicRouter.on("/admin", () => showView("admin"));
MosaicRouter.notFound(() => MosaicRouter.replace("/"));

function showView(name) {
  currentView = name;
  closeNavSheet(); // any view change closes the ☰ menu (bible NavMenu pattern)
  // The admin view is gated client-side too: a non-admin (or a not-yet-authed
  // deep link, where window.__me is unset) is bounced home — the brain's
  // /api/admin/* is default-deny. (!isAdmin() is true when __me is unset,
  // unlike isReadOnly() which is falsy then.)
  if (name === "admin" && !isAdmin()) {
    MosaicRouter.replace("/");
    return;
  }
  document.querySelectorAll("#nav-sheet button[data-view]").forEach((x) =>
    x.classList.toggle("active", x.dataset.view === name)
  );
  document.querySelectorAll(".view").forEach((x) => x.classList.toggle("active", x.id === `view-${name}`));
  if (name === "search") {
    if (!searchHits.length) doSearch();
    $("search-q").focus();
  } else if (name === "channels") {
    loadChannels();
  } else if (name === "playlists") {
    loadRecent();
  } else if (name === "tools") {
    showTool(currentTool);
  } else if (name === "home") {
    stopDrill();
  } else if (name === "admin") {
    loadAdmin();
  }
  if (name !== "tools") stopSrcPreview();
}

function showTool(name) {
  currentTool = name;
  document.querySelectorAll("#tool-tabs button").forEach((x) =>
    x.classList.toggle("active", x.dataset.tool === name)
  );
  document.querySelectorAll(".tool").forEach((x) => x.classList.toggle("active", x.id === `tool-${name}`));
  if (name === "queue") refreshQueueNow();
  if (name === "offline") renderOffline();
  if (name === "reorg") loadReorgCollections();
  if (name === "sounds") loadSources();
  if (name === "enrich") refreshEnrichBadge();
  if (name !== "sounds") stopSrcPreview();
}

document.querySelectorAll("#nav-sheet button[data-view]").forEach((b) =>
  b.addEventListener("click", () => MosaicRouter.go(VIEW_PATHS[b.dataset.view]))
);
document.querySelectorAll("#tool-tabs button[data-tool]").forEach((b) =>
  b.addEventListener("click", () => showTool(b.dataset.tool))
);

// ── nav sheet (the ☰ bottom sheet, the bible-app pattern) ───────────────
// One shell-level sheet opened by the topbar ☰; a 3-column icon+label nav
// grid + the account row. Tapping an item navigates (showView closes it);
// Esc and the backdrop close it.
function openNavSheet() { $("nav-sheet").classList.remove("hidden"); }
function closeNavSheet() { $("nav-sheet").classList.add("hidden"); }
$("nav-menu-btn").addEventListener("click", openNavSheet);
document.querySelectorAll("#nav-sheet [data-close]").forEach((b) => (b.onclick = closeNavSheet));
document.addEventListener("keydown", (e) => { if (e.key === "Escape") closeNavSheet(); });

// ── admin (user management over the brain's /api/admin/* — admin-only) ───
// The brain's default-deny authz requires the caller's JWT role to be admin;
// the view is additionally gated client-side (the nav item + the showView
// bounce). The role ladder comes from GET /api/iam. NOTE: the brain's
// PUT /api/admin/users/{id} REPLACES the whole user and the password hash is
// never returned, so a full-PUT (the enabled toggle) clears the password —
// the admin resets it via the 🔑 button. Role changes use the single-role
// endpoints (POST/DELETE .../roles/{roleId}) to avoid that.
let adminRoles = [];      // [{role, level}] from GET /api/iam
let adminDefaultRole = "";
let adminUsers = [];      // the user list from GET /api/admin/users

function isAdmin() {
  return !!(window.__me && window.__me.role === "admin");
}

async function loadAdmin() {
  if (!isAdmin()) return;
  try {
    const iam = await api("/api/iam");
    adminRoles = (iam.roles || []).slice().sort((a, b) => (a.level || 0) - (b.level || 0));
    adminDefaultRole = iam.default_role || "";
  } catch (e) {
    adminRoles = [];
    adminDefaultRole = "";
  }
  const sel = $("admin-new-role");
  if (sel) {
    sel.innerHTML = adminRoles
      .map((r) => `<option value="${esc(r.role)}">${esc(r.role)}</option>`)
      .join("");
    const def = adminDefaultRole || (adminRoles[0] && adminRoles[0].role) || "";
    if (def) sel.value = def;
  }
  await loadAdminUsers();
}

async function loadAdminUsers() {
  if (!isAdmin()) return;
  let r;
  try {
    r = await api("/api/admin/users");
  } catch (e) {
    $("admin-users").innerHTML = `<p class="error">${esc(e.message)}</p>`;
    return;
  }
  adminUsers = r.users || [];
  renderAdminUsers();
}

function adminRoleOptions(selected) {
  // A "—" placeholder so a user with no role isn't shown a role they don't have.
  const placeholder = `<option value=""${!selected ? " selected" : ""}>—</option>`;
  return placeholder + adminRoles
    .map((r) => `<option value="${esc(r.role)}"${r.role === selected ? " selected" : ""}>${esc(r.role)}</option>`)
    .join("");
}

function renderAdminUsers() {
  const box = $("admin-users");
  if (!adminUsers.length) {
    box.innerHTML = `<p class="muted">Keine Benutzer.</p>`;
    return;
  }
  box.innerHTML = adminUsers
    .map((u) => {
      const email = u.email ? ` <span class="muted">· ${esc(u.email)}</span>` : "";
      const curRole = (u.roles || [])[0] || "";
      return `
    <div class="pl-row admin-user-row">
      <span class="t-no"></span>
      <span class="t-title">${esc(u.username)}${email}</span>
      <span class="t-meta muted">${u.enabled ? "aktiv" : "deaktiviert"}</span>
      <span class="t-dur"></span>
      <span class="t-actions">
        <select class="admin-role" data-user="${esc(u.id)}" title="Rolle">${adminRoleOptions(curRole)}</select>
        <label class="admin-enabled" title="Aktiviert / deaktiviert"><input type="checkbox" data-user="${esc(u.id)}"${u.enabled ? " checked" : ""}> aktiv</label>
        <button class="act" data-admin-pw="${esc(u.id)}" title="Passwort zurücksetzen">🔑</button>
        <button class="act danger" data-admin-del="${esc(u.id)}" title="Löschen">✕</button>
      </span>
    </div>`;
    })
    .join("");
}

// Create: POST /api/admin/users (the IamUser body has NO plain-password
// field — only password_hash) + a second PUT .../password to set it.
$("admin-create-form").addEventListener("submit", async (e) => {
  e.preventDefault();
  const username = $("admin-new-username").value.trim();
  const password = $("admin-new-password").value;
  const role = $("admin-new-role").value;
  if (!username) return toast("Benutzername fehlt", true);
  if (!password) return toast("Passwort fehlt", true);
  try {
    const r = await api("/api/admin/users", {
      method: "POST",
      body: JSON.stringify({ username, roles: [role], enabled: true }),
    });
    await api(`/api/admin/users/${r.id}/password`, {
      method: "PUT",
      body: JSON.stringify({ password }),
    });
    $("admin-create-form").reset();
    toast(`Benutzer „${username}“ angelegt`);
    await loadAdminUsers();
  } catch (err) {
    toast("Anlegen fehlgeschlagen: " + err.message, true);
  }
});

// User-list mutations (delegated): role change + the enabled toggle fire on
// `change`; password reset + delete fire on `click`.
$("admin-users").addEventListener("change", async (e) => {
  const t = e.target;
  if (t.classList && t.classList.contains("admin-role")) {
    const id = t.dataset.user;
    const newRole = t.value;
    const u = adminUsers.find((x) => x.id === id);
    const oldRole = (u && u.roles ? u.roles : [])[0] || "";
    if (oldRole === newRole) return;
    try {
      if (oldRole) await api(`/api/admin/users/${id}/roles/${encodeURIComponent(oldRole)}`, { method: "DELETE" });
      if (newRole) await api(`/api/admin/users/${id}/roles/${encodeURIComponent(newRole)}`, { method: "POST", body: JSON.stringify({ role: newRole }) });
      toast(`Rolle von „${(u && u.username) || id}“ → ${newRole || "(keine)"}`);
    } catch (err) {
      toast("Rolle ändern fehlgeschlagen: " + err.message, true);
    }
    await loadAdminUsers();
  } else if (t.tagName === "INPUT" && t.type === "checkbox" && t.dataset.user) {
    const id = t.dataset.user;
    const enabled = t.checked;
    const u = adminUsers.find((x) => x.id === id);
    if (!enabled && !confirm(`Benutzer „${(u && u.username) || id}“ deaktivieren? (Das Passwort wird dabei zurückgesetzt — danach per 🔑 neu setzen.)`)) {
      t.checked = true;
      return;
    }
    try {
      // The brain's PUT replaces the whole user, so fetch the full record
      // (snake_case) and send it back with the changed `enabled`.
      const full = await api(`/api/admin/users/${id}`);
      full.enabled = enabled;
      await api(`/api/admin/users/${id}`, { method: "PUT", body: JSON.stringify(full) });
      toast(`Benutzer „${(u && u.username) || id}“ ${enabled ? "aktiviert" : "deaktiviert"}`);
    } catch (err) {
      toast("Ändern fehlgeschlagen: " + err.message, true);
    }
    await loadAdminUsers();
  }
});

$("admin-users").addEventListener("click", async (e) => {
  const pw = e.target.closest("[data-admin-pw]");
  if (pw) {
    const id = pw.dataset.adminPw;
    const u = adminUsers.find((x) => x.id === id);
    const password = prompt(`Neues Passwort für „${(u && u.username) || id}“:`);
    if (password === null) return;
    if (!password) return toast("Passwort leer — abgebrochen", true);
    try {
      await api(`/api/admin/users/${id}/password`, { method: "PUT", body: JSON.stringify({ password }) });
      toast(`Passwort von „${(u && u.username) || id}“ zurückgesetzt`);
    } catch (err) {
      toast("Passwort zurücksetzen fehlgeschlagen: " + err.message, true);
    }
    return;
  }
  const del = e.target.closest("[data-admin-del]");
  if (del) {
    const id = del.dataset.adminDel;
    const u = adminUsers.find((x) => x.id === id);
    if (!confirm(`Benutzer „${(u && u.username) || id}“ wirklich löschen?`)) return;
    try {
      await api(`/api/admin/users/${id}`, { method: "DELETE" });
      toast(`Benutzer „${(u && u.username) || id}“ gelöscht`);
      await loadAdminUsers();
    } catch (err) {
      toast("Löschen fehlgeschlagen: " + err.message, true);
    }
  }
});

// ── ask — the /api/assistant/chat surface (the bible Ask, ADR 0178) ──────
// Streaming SSE (sources / react / delta / error / done), markdown + the
// collapsible ReAct plan (ask-md.js), the persona select, the per-chat tool
// allowlist and the file attach — over the assistant REST the mosaic brain
// emits for this tessera (personas: the aria-copilot composite).
const ASK_PERSONAS = [
  { name: "", label: "Standard" },
  { name: "anbetung", label: "Anbetung (Sets & Abende)" },
  { name: "predigt", label: "Predigt (Forschung)" },
  { name: "mediathek", label: "Mediathek (Katalog)" },
];
let askMsgs = [];   // {role, text, react, sources, model}
let askBusy = false;
let askFiles = [];  // {name, id} (the ADR 0178 upload ids)
let askToolDefs = null;
let askModels = null; // ADR 0184: {catalog, default, selectable} from /api/chat-models
const ASK_MODEL_LS = "mosaic_aide_model"; // one user preference, shared with the /aide framework page

function srcLabel(meta) {
  if (!meta) return "Quelle";
  if (meta.name) return meta.name;
  if (meta.title) return meta.title;
  const parts = [];
  for (const k of ["artist", "album", "title", "date", "collection", "book"]) if (meta[k]) parts.push(meta[k]);
  return parts.join(" · ") || "Quelle";
}
function askRender() {
  const log = $("ask-log");
  log.innerHTML = askMsgs.map((m) => {
    if (m.role === "user") return `<div class="msg user">${esc(m.text)}</div>`;
    if (m.role === "system") return `<div class="msg system">${esc(m.text)}</div>`;
    const react = m.react.length ? `<div class="react-plan-wrap">${window.AskMd.renderPlan(m.react)}</div>` : "";
    const text = `<div class="msg-text">${m.text ? window.AskMd.renderMarkdown(m.text) : '<span class="muted">denke nach …</span>'}</div>`;
    const via = m.model ? `<div class="ask-via">via ${esc(m.model)}</div>` : "";
    const sources = (m.sources || []).map((s, i) =>
      `<span class="src"><span class="src-ref">[${i + 1}]</span> ${esc(srcLabel(s.meta))}${s.quote ? `<span class="src-quote"> — ${esc(String(s.quote).slice(0, 140))}</span>` : ""}</span>`
    ).join("");
    return `<div class="msg assistant">${react}${text}${via}${sources ? `<div class="sources">${sources}</div>` : ""}</div>`;
  }).join("");
  log.scrollTop = log.scrollHeight;
}
// The SSE reader (the bible stream_chat in plain JS): event:/data: frames,
// a TextDecoder in streaming mode so a multi-byte char split across chunks
// is carried over.
async function askOnSse(res, m) {
  const reader = res.body.getReader();
  const dec = new TextDecoder("utf-8");
  let buf = "", ev = "message";
  for (;;) {
    const { done, value } = await reader.read();
    if (done) break;
    buf += dec.decode(value, { stream: true });
    let nl;
    while ((nl = buf.indexOf("\n")) !== -1) {
      const line = buf.slice(0, nl).replace(/\r$/, "");
      buf = buf.slice(nl + 1);
      if (!line) continue;
      if (line.startsWith("event:")) ev = line.slice(6).trim();
      else if (line.startsWith("data:")) {
        const data = line.slice(5).trim();
        if (ev === "sources") { try { m.sources = JSON.parse(data); } catch (e) {} }
        else if (ev === "react") { try { m.react.push(JSON.parse(data)); } catch (e) {} }
        else if (ev === "delta") { if (m.text === "…") m.text = data; else m.text += data; }
        else if (ev === "error") { m.text = (m.text === "…" ? "" : m.text) + `\n\n⚠ ${data}`; }
        else if (ev === "done") {
          try {
            const d = JSON.parse(data);
            if (d.answer) m.text = d.answer;
            if (Array.isArray(d.sources) && d.sources.length) m.sources = d.sources;
            if (!m.react.length && Array.isArray(d.react_trace)) m.react = d.react_trace;
            if (d.model) m.model = d.model;
          } catch (e) {}
        }
        ev = "message";
        askRender();
      }
    }
  }
}
async function askSend() {
  const q = $("ask-text").value.trim();
  if (!q || askBusy) return;
  askBusy = true;
  $("ask-send").disabled = true;
  askMsgs.push({ role: "user", text: q });
  const m = { role: "assistant", text: "…", react: [], sources: [] };
  askMsgs.push(m);
  askRender();
  $("ask-text").value = "";
  try {
    const body = { query: q, stream: true, top_k: 5, agent: true };
    const persona = $("ask-persona").value;
    if (persona) body.persona = persona;
    const model = $("ask-model").value;
    if (model) body.model = model;
    if (askFiles.length) body.files = askFiles.map((f) => f.id);
    const tools = [...document.querySelectorAll("#ask-tools input:checked")].map((c) => c.value);
    if (tools.length) body.tools = tools; // empty = all tools (ADR 0178)
    const res = await fetch("/api/assistant/chat", {
      method: "POST",
      headers: { "Content-Type": "application/json", Authorization: `Bearer ${MosaicLogin.token()}` },
      body: JSON.stringify(body),
    });
    if (!res.ok) {
      const e = await res.json().catch(() => ({}));
      throw new Error(e.error || `HTTP ${res.status}`);
    }
    await askOnSse(res, m);
    askFiles = [];
    askRenderChips();
  } catch (e) {
    m.text = (m.text === "…" ? "" : m.text) + `\n\n⚠ ${String(e.message || e)}`;
    askRender();
  }
  askBusy = false;
  $("ask-send").disabled = false;
}
function askRenderChips() {
  $("ask-chips").innerHTML = askFiles.map((f, i) =>
    `<span class="ask-attach-chip">📄 ${esc(f.name)} <span class="x" data-ask-del="${i}">×</span></span>`
  ).join("");
}
// Example prompts: fill the composer (the AI YouTube-download flows).
document.querySelector(".ask-examples").addEventListener("click", (e) => {
  const b = e.target.closest("[data-ask-ex]");
  if (!b) return;
  const t = $("ask-text");
  t.value = b.dataset.askEx;
  t.focus();
});
async function askLoadTools() {
  if (askToolDefs) return;
  try {
    const r = await api("/api/assistant/tools");
    askToolDefs = Array.isArray(r) ? r : r.tools || [];
  } catch (e) {
    askToolDefs = [];
  }
  $("ask-tools").innerHTML = askToolDefs.length
    ? askToolDefs.map((t) => `<label class="tool-chk"><input type="checkbox" value="${esc(t.name)}"> ${esc(t.name)}${t.about ? ` <span class="muted">— ${esc(t.about)}</span>` : ""}</label>`).join("")
    : '<span class="muted">Keine Werkzeuge deklariert.</span>';
}
async function askLoadModels() {
  try {
    const cfg = await api("/api/chat-models");
    if (!cfg || !Array.isArray(cfg.selectable) || !cfg.selectable.length) return;
    askModels = cfg;
    const sel = $("ask-model");
    sel.innerHTML =
      `<option value="">App-Standard</option>` +
      cfg.selectable.map((m) => `<option value="${m}">${m}</option>`).join("");
    let saved = "";
    try { saved = localStorage.getItem(ASK_MODEL_LS) || ""; } catch (e) {}
    sel.value = cfg.selectable.includes(saved) ? saved : "";
    sel.classList.remove("hidden");
    askRenderModelsAdmin(cfg);
  } catch (e) { /* no session / feature off: the picker stays hidden */ }
}
function askRenderModelsAdmin(cfg) {
  if (!window.__me || window.__me.role !== "admin") return;
  const box = $("ask-models-admin");
  const cat = Array.isArray(cfg.catalog) ? cfg.catalog : [];
  const names = cat.map((m) => m.name);
  const def = cfg.default && names.includes(cfg.default) ? cfg.default : "";
  const selSet = new Set(cfg.selectable || []);
  box.innerHTML =
    `<details>` +
      `<summary>Chat-Modelle (Admin)</summary>` +
      `<div class="ask-am-row">Standard für alle: ` +
        `<select id="am-default"><option value="">(keiner: der Router entscheidet)</option>` +
        cat.map((m) => `<option value="${m.name}"${m.name === def ? " selected" : ""}>${m.name}</option>`).join("") +
        `</select></div>` +
      `<div class="ask-am-hint">Wählbar für Benutzer:</div>` +
      cat.map((m) => `<label class="ask-am-chk"><input type="checkbox" class="am-sel" value="${m.name}"${selSet.has(m.name) ? " checked" : ""}> ${m.name}</label>`).join("") +
      `<div class="ask-am-actions"><button type="button" id="am-save" class="ask-new">Speichern</button><span class="ask-am-status" id="am-status"></span></div>` +
    `</details>`;
  box.classList.remove("hidden");
  $("am-save").addEventListener("click", async () => {
    const st = $("am-status");
    const d = $("am-default").value;
    const s = [...document.querySelectorAll(".am-sel:checked")].map((c) => c.value);
    if (!s.length) { st.textContent = "Mindestens ein Modell wählen."; return; }
    if (d && !s.includes(d)) { st.textContent = "Der Standard muss ein wählbares Modell sein."; return; }
    try {
      await api("/api/admin/chat-models", { method: "POST", body: JSON.stringify({ default: d || null, selectable: s }) });
      st.textContent = "Gespeichert.";
      await askLoadModels();
    } catch (e) { st.textContent = `Fehler: ${e.message}`; }
  });
}
function askWire() {
  $("ask-persona").innerHTML = ASK_PERSONAS.map((p) => `<option value="${p.name}">${p.label}</option>`).join("");
  $("ask-model").addEventListener("change", () => {
    try { localStorage.setItem(ASK_MODEL_LS, $("ask-model").value); } catch (e) {}
  });
  askLoadModels();
  $("ask-send").addEventListener("click", askSend);
  $("ask-text").addEventListener("keydown", (e) => {
    if (e.key === "Enter" && !e.shiftKey) { e.preventDefault(); askSend(); }
  });
  $("ask-new").addEventListener("click", () => { askMsgs = []; askFiles = []; askRender(); askRenderChips(); });
  $("ask-tools-btn").addEventListener("click", async () => {
    $("ask-options").classList.toggle("hidden");
    $("ask-tools-btn").classList.toggle("active");
    await askLoadTools();
  });
  $("ask-file").addEventListener("change", async (e) => {
    for (const f of e.target.files) {
      if (f.size > 200 * 1024) { toast(`„${f.name}“ ist größer als 200 KB`, true); continue; }
      try {
        const r = await api("/api/assistant/upload", { method: "POST", body: JSON.stringify({ name: f.name, content: await f.text() }) });
        askFiles.push({ name: f.name, id: r.id });
        askRenderChips();
      } catch (err) { toast(`Anhängen fehlgeschlagen: ${err.message}`, true); }
    }
    e.target.value = "";
  });
  $("ask-chips").addEventListener("click", (e) => {
    const x = e.target.closest("[data-ask-del]");
    if (!x) return;
    askFiles.splice(Number(x.dataset.askDel), 1);
    askRenderChips();
  });
}

// ── browse (home cards, library drill-down, album view) ─────────────────
//
// Spotify/Plex style: the "Medien" view opens on a home of card rows
// (Sprachen, Genres, top Künstler). Clicking a card drills down —
// language → genre → albums → album detail. The old flat
// artist/album/details-list is kept as the "Künstler" drill mode.

let drill = { mode: "folders", path: [] };   // path = ["Deutsch", "Geistliches"]
let albumState = null;                        // {collection, artist, album} | null
let albumStickyObs = null;                    // IntersectionObserver for #al-sticky

function allLibraryTracks() {
  return (
    library?.collections?.flatMap((c) => c.artists.flatMap((a) => a.albums.flatMap((al) => al.tracks))) || []
  );
}

async function loadLibrary() {
  try {
    library = await api("/dl/library");
  } catch (e) {
    $("home-rows").innerHTML = `<p class="error">${esc(e.message)}</p>`;
    return;
  }
  const n = allLibraryTracks().length;
  $("lib-total").textContent = n ? `${n} Titel` : "";
  updateToolsCount();
  renderHome();
}

// ── art resolution: /art/<id> (embedded) → /art/cache/<key> (fetched) →
// generated gradient tile (name-derived, always available offline). ──────
function tileColor(seed) {
  let h = 0;
  for (const c of String(seed ?? "")) h = (h * 31 + c.charCodeAt(0)) >>> 0;
  const hue = h % 360;
  const hue2 = (hue + 40 + (h % 50)) % 360;
  return `linear-gradient(135deg, hsl(${hue} 45% 30%), hsl(${hue2} 55% 18%))`;
}

function artImgHtml(name, srcs) {
  // srcs: ordered candidate URLs; the last failure falls to the tile.
  // Chain + name ride in an esc()-escaped data attribute walked by a single
  // onerror: an inline handler cannot carry arbitrary strings (a quote in a
  // title truncates the attribute → SyntaxError), and duplicate onerror
  // attributes are dropped by the HTML parser.
  const first = srcs.length ? esc(srcs[0]) : "data:,";
  return `<img class="card-art" loading="lazy" src="${first}" data-art="${esc(JSON.stringify({ n: name, s: srcs }))}" onerror="artFall(this)" alt="">`;
}

function artFall(img) {
  let d;
  try { d = JSON.parse(img.getAttribute("data-art") || "{}"); } catch (e) { d = { n: "", s: [] }; }
  const s = Array.isArray(d.s) ? d.s : [];
  const step = (img.__artStep = (img.__artStep || -1) + 1);
  if (step < s.length - 1) img.src = s[step + 1];
  else tileify(img, d.n);
}

function tileify(img, name) {
  const d = document.createElement("div");
  d.className = "card-art tile";
  d.style.background = tileColor(name);
  d.textContent = (name || "?").trim().charAt(0).toUpperCase();
  img.replaceWith(d);
}

// The full art chain: embedded art → the enrichment cache (album key —
// the server answers the interpreter image as its fallback; for loose
// tracks the artist key, album left empty) → the gradient tile (artFall).
function artSrcs(artId, artist, album) {
  const srcs = [];
  if (artId) srcs.push(`/art/${artId}`);
  if (artist) srcs.push(`/art/cache/${encodeURIComponent(`musik|${artist}|${album || ""}`)}`);
  return srcs;
}

// The first playable track id of a list of library track objects (cards
// represent many tracks; casting starts at the first playable one).
function firstPlayableId(tracks) {
  for (const t of tracks || []) {
    if (t && t.id != null && t.playable !== false) return t.id;
  }
  return null;
}

// A card: cover + name + sub + optional hover play + optional cast.
function cardHtml(opts) {
  const { name, sub, art, play, data, cast } = opts;
  const playBtn = play
    ? `<button class="card-play" data-play-ids="${play}" title="Abspielen">▶</button>`
    : "";
  const castBtn = cast != null
    ? `<button class="card-cast cast-btn" data-act="cast" data-id="${cast}" data-title="${esc(name)}" title="Auf Google Home senden">📡</button>`
    : "";
  return `<div class="card" data-card="${data || ""}">
    <div class="card-cover">${art || `<div class="card-art tile" style="background:${tileColor(name)}">${(name || "?").charAt(0).toUpperCase()}</div>`}${playBtn}${castBtn}</div>
    <div class="card-name" title="${esc(name)}">${esc(name)}</div>
    ${sub ? `<div class="card-sub muted">${esc(sub)}</div>` : ""}
  </div>`;
}

// ── home ──────────────────────────────────────────────────────────────────
function stopDrill() {
  drill = { mode: "folders", path: [] };
  albumState = null;
  $("library-drill").classList.add("hidden");
  $("album-view").classList.add("hidden");
  $("home-hero").classList.remove("hidden");
  $("home-rows").classList.remove("hidden");
}

function renderHome() {
  const box = $("home-rows");
  const hero = $("home-hero");
  if (!library.collections?.length) {
    hero.innerHTML = "";
    box.innerHTML = `<p class="muted">Die Bibliothek ist leer.</p>`;
    return;
  }
  const hour = new Date().getHours();
  const greet = hour < 5 ? "Gute Nacht" : hour < 11 ? "Guten Morgen" : hour < 18 ? "Guten Tag" : "Guten Abend";
  hero.innerHTML = `<div class="hero-greet"><h1>${greet}.</h1><p class="muted">Deine Musik, deine Predigten — ${library.total || allLibraryTracks().length} Titel in ${library.collections.length} Sammlungen.</p></div>`;

  const rows = [];
  const musik = library.collections.find((c) => c.name === "musik");
  if (musik) {
    // Sprachen (top-level folders of the reorged tree)
    const langs = folderLevels(musik, 1);
    if (langs.length)
      rows.push(rowHtml("Sprachen", langs.slice(0, 12).map((l) =>
        cardHtml({
          name: l.name,
          sub: `${l.count} Titel`,
          art: l.art,
          play: l.ids.join(","),
          data: `folder:${encodeURIComponent(l.name)}`,
          cast: l.ids[0],
        })
      )));
    // Genres (second level of the folder tree, aggregated across languages)
    const genres = folderLevels(musik, 2);
    if (genres.length)
      rows.push(rowHtml("Genres", genres.slice(0, 18).map((g) =>
        `<span class="chip" data-chip-genre="${encodeURIComponent(g.name)}">${esc(g.name)} <small>${g.count}</small></span>`
      ), true));
    // Top artists
    const arts = [...musik.artists].sort((a, b) => trackCount(b) - trackCount(a)).slice(0, 24);
    if (arts.length)
      rows.push(rowHtml("Künstler", arts.map((a) =>
        cardHtml({
          name: a.name,
          sub: `${trackCount(a)} Titel`,
          art: artImgHtml(a.name, artSrcs(a.art_id, a.name, "")),
          play: artistIds(a).join(","),
          data: `artist:${encodeURIComponent(a.name)}`,
          cast: firstPlayableId(a.albums.flatMap((al) => al.tracks)),
        })
      )));
  }
  // Playlists shortcut row
  if (playlistsCache.length)
    rows.push(rowHtml("Playlists", playlistsCache.slice(0, 12).map((p) =>
      `<div class="card card-playlist" data-pl-open="${p.id}">
        <div class="card-cover pl-cover"><span>≡</span><button class="card-cast cast-btn" data-act="cast-pl" data-id="${p.id}" data-title="${esc(p.name)}" title="Auf Google Home senden">📡</button></div>
        <div class="card-name">${esc(p.name)}</div>
        <div class="card-sub muted">${p.items ? p.items.length : 0} Titel</div>
      </div>`
    )));
  box.innerHTML = rows.join("");
}

function rowHtml(title, cards, compact) {
  return `<section class="home-row${compact ? " compact" : ""}">
    <h2>${esc(title)}</h2>
    <div class="row-cards">${cards.join("")}</div>
  </section>`;
}

function trackCount(artist) {
  return artist.albums.reduce((n, al) => n + al.tracks.length, 0);
}
function artistIds(artist) {
  return artist.albums.flatMap((al) => al.tracks.map((t) => t.id));
}

// Aggregate tracks by folder level (rel_path segments, collection prefix
// dropped): level 1 = Sprache, level 2 = Genre.
function folderLevels(collection, level) {
  const tracks = collection.artists.flatMap((a) => a.albums.flatMap((al) => al.tracks));
  const map = new Map();
  for (const t of tracks) {
    let segs = (t.rel_path || "").split("/").filter(Boolean);
    if (segs.length > 1 && segs[0] === collection.name) segs = segs.slice(1);
    const key = segs.slice(0, level).join(" / ") || "(root)";
    let e = map.get(key);
    if (!e) {
      e = { name: key.split(" / ").pop(), count: 0, ids: [], art: null };
      map.set(key, e);
    }
    e.count++;
    e.ids.push(t.id);
    if (!e.art && t.has_art) e.art = artImgHtml(key, [`/art/${t.id}`]);
  }
  return [...map.values()].sort((a, b) => b.count - a.count || a.name.localeCompare(b.name, "de"));
}

// ── drill-down (card grid) ────────────────────────────────────────────────
function openDrill(mode, path) {
  drill = { mode, path: path || [] };
  albumState = null;
  $("home-hero").classList.add("hidden");
  $("home-rows").classList.add("hidden");
  $("album-view").classList.add("hidden");
  $("library-drill").classList.remove("hidden");
  renderDrill();
}

function stopAlbum() {
  albumState = null;
  $("album-view").classList.add("hidden");
  if (drill.path.length || currentView === "home") {
    $("library-drill").classList.remove("hidden");
  }
}

function renderDrill() {
  const crumb = $("drill-crumb");
  const grid = $("drill-grid");
  const musik = library.collections.find((c) => c.name === "musik");
  const parts = [{ label: "Medien", act: () => stopDrill() }];
  if (drill.mode === "artists") parts.push({ label: "Künstler", act: () => openDrill("artists", []) });
  else if (drill.mode === "genre") parts.push({ label: drill.path[0], act: () => stopDrill() });
  else drill.path.forEach((p, i) =>
    parts.push({ label: p, act: () => openDrill("folders", drill.path.slice(0, i + 1)) })
  );
  crumb.innerHTML = parts
    .map((p, i) => `<button class="crumb" data-crumb="${i}">${esc(p.label)}</button>`)
    .join('<span class="crumb-sep">/</span>');
  crumb.querySelectorAll("[data-crumb]").forEach((b) =>
    b.addEventListener("click", () => parts[Number(b.dataset.crumb)].act())
  );

  const cards = drill.mode === "genre" ? genreCards(musik, drill.path[0]) : drillCards(musik);
  grid.innerHTML = cards.length
    ? cards.join("")
    : `<p class="muted">Keine Alben in diesem Genre — zurück zum Start.</p>`;
}

// Albums across all languages whose second folder level is this genre.
function genreCards(musik, genre) {
  if (!musik) return [];
  const tracks = musik.artists.flatMap((a) => a.albums.flatMap((al) => al.tracks));
  const seen = new Map();
  for (const t of tracks) {
    let segs = (t.rel_path || "").split("/").filter(Boolean);
    if (segs.length > 1 && segs[0] === "musik") segs = segs.slice(1);
    if (segs[1] !== genre) continue;
    const key = `${t.artist}¦${t.album}`;
    if (!seen.has(key)) seen.set(key, { artist: t.artist, album: t.album, lang: segs[0], tracks: [] });
    seen.get(key).tracks.push(t);
  }
  return [...seen.values()].sort((a, b) => (a.lang + a.artist).localeCompare(b.lang + b.artist, "de")).map((al) =>
    cardHtml({
      name: al.album || "(ohne Album)",
      sub: `${al.lang} · ${al.artist}`,
      art: artImgHtml(al.album || al.artist, artSrcs((al.tracks.find((t) => t.has_art) || {}).id, al.artist, al.album)),
      play: al.tracks.map((t) => t.id).join(","),
      data: `album:${encodeURIComponent(al.artist)}¦${encodeURIComponent(al.album)}`,
      cast: firstPlayableId(al.tracks),
    })
  );
}

function drillCards(musik) {
  if (!musik) return [];
  const { mode, path } = drill;
  if (mode === "artists") {
    const arts = [...musik.artists].sort((a, b) => a.name.localeCompare(b.name, "de"));
    return arts.map((a) =>
      cardHtml({
        name: a.name,
        sub: `${trackCount(a)} Titel · ${a.albums.length} Alben`,
        art: artImgHtml(a.name, artSrcs(a.art_id, a.name, "")),
        play: artistIds(a).join(","),
        data: `artist:${encodeURIComponent(a.name)}`,
        cast: firstPlayableId(a.albums.flatMap((al) => al.tracks)),
      })
    );
  }
  // folders mode: walk the rel_path tree to the current depth.
  // Layout: L1 Sprache → L2 Genre → L3 Künstler → L4 Album → files.
  const tracks = musik.artists.flatMap((a) => a.albums.flatMap((al) => al.tracks));
  if (path.length >= 3) {
    // at artist depth: show the ALBUMS living in this artist folder
    const seen = new Map();
    for (const t of tracks) {
      let segs = (t.rel_path || "").split("/").filter(Boolean);
      if (segs.length > 1 && segs[0] === "musik") segs = segs.slice(1);
      if (segs.slice(0, 3).join("") !== path.join("")) continue;
      const key = `${t.artist}¦${t.album}`;
      if (!seen.has(key)) seen.set(key, { artist: t.artist, album: t.album, tracks: [] });
      seen.get(key).tracks.push(t);
    }
    return [...seen.values()].map((al) =>
      cardHtml({
        name: al.album || "(ohne Album)",
        sub: al.artist,
        art: artImgHtml(al.album || al.artist, artSrcs((al.tracks.find((t) => t.has_art) || {}).id, al.artist, al.album)),
        play: al.tracks.map((t) => t.id).join(","),
        data: `album:${encodeURIComponent(al.artist)}¦${encodeURIComponent(al.album)}`,
        cast: firstPlayableId(al.tracks),
      })
    );
  }
  // otherwise: the folders at the next level
  const levels = folderLevelsAt(musik, path);
  return levels.map((l) =>
    cardHtml({
      name: l.name,
      sub: `${l.count} Titel`,
      art: l.art,
      play: l.ids.join(","),
      data: `folder:${encodeURIComponent(l.full)}`,
      cast: l.ids[0],
    })
  );
}

function folderLevelsAt(musik, prefix) {
  const tracks = musik.artists.flatMap((a) => a.albums.flatMap((al) => al.tracks));
  const map = new Map();
  for (const t of tracks) {
    let segs = (t.rel_path || "").split("/").filter(Boolean);
    if (segs.length > 1 && segs[0] === "musik") segs = segs.slice(1);
    if (prefix.length && segs.slice(0, prefix.length).join("\x00") !== prefix.join("\x00")) continue;
    const next = segs[prefix.length];
    if (!next) continue;
    const full = segs.slice(0, prefix.length + 1).join(" / ");
    let e = map.get(full);
    if (!e) {
      e = { name: next, full, count: 0, ids: [], art: null };
      map.set(full, e);
    }
    e.count++;
    e.ids.push(t.id);
    if (!e.art && t.has_art) e.art = artImgHtml(full, [`/art/${t.id}`]);
  }
  return [...map.values()].sort((a, b) => b.count - a.count || a.name.localeCompare(b.name, "de"));
}

// ── album detail ──────────────────────────────────────────────────────────
function openAlbum(artist, album) {
  const musik = library.collections.find((c) => c.name === "musik");
  const a = musik?.artists.find((x) => x.name === artist);
  const al = a?.albums.find((x) => x.name === album);
  if (!al) return;
  albumState = { artist, album };
  $("al-sticky").classList.remove("stuck");
  $("home-hero").classList.add("hidden");
  $("home-rows").classList.add("hidden");
  $("library-drill").classList.add("hidden");
  $("album-view").classList.remove("hidden");
  const ids = al.tracks.map((t) => t.id).join(",");
  const art = artImgHtml(album, artSrcs(al.art_id, artist, album));
  $("album-hero").innerHTML = `
    <div class="al-cover">${art || `<div class="card-art tile" style="background:${tileColor(album)}">${album.charAt(0).toUpperCase()}</div>`}</div>
    <div class="al-meta">
      <div class="al-kind muted">Album</div>
      <h1>${esc(album)}</h1>
      <div class="al-artist">${esc(artist)}${al.year ? ` <span class="muted">· ${esc(al.year)}</span>` : ""}</div>
      <div class="al-count muted">${al.tracks.length} Titel</div>
      <div class="row al-actions">
        <button class="big" data-act="playall-album" data-artist="${esc(artist)}" data-album="${esc(album)}">▶ Album abspielen</button>
        <button class="ghost" data-act="pladd-album" data-artist="${esc(artist)}" data-album="${esc(album)}">＋ Zur Playlist</button>
        <button class="ghost" data-act="dl-album" data-artist="${esc(artist)}" data-album="${esc(album)}">⬇ Album herunterladen</button>
      </div>
    </div>`;
  $("album-tracks").innerHTML = al.tracks.map((t, i) => trackRowHtml(t, { artist, album, idx: i })).join("");
  const back = () => openDrill("artists", []);
  const b = document.createElement("button");
  b.className = "ghost al-back";
  b.textContent = "←";
  b.title = "Zurück";
  b.addEventListener("click", back);
  $("album-hero").prepend(b);
  // compact sticky toolbar while scrolling the track list (phone pattern)
  $("al-sticky-title").textContent = `${artist} – ${album}`;
  $("al-sticky-back").onclick = back;
  const sp = $("al-sticky-play");
  sp.dataset.act = "playall-album";
  sp.dataset.artist = artist;
  sp.dataset.album = album;
  if (albumStickyObs) albumStickyObs.disconnect();
  const topbarH = document.querySelector(".topbar")?.offsetHeight || 0;
  albumStickyObs = new IntersectionObserver(
    (entries) => {
      const vis = entries[0]?.isIntersecting;
      $("al-sticky").classList.toggle("stuck", !!albumState && !vis);
    },
    { rootMargin: `-${topbarH}px 0px 0px 0px` }
  );
  albumStickyObs.observe($("album-hero"));
}

function playIds(ids) {
  const byId = new Map(allLibraryTracks().map((t) => [t.id, t]));
  const list = ids.map((id) => byId.get(Number(id))).filter(Boolean);
  if (list.length) playContext(list, 0);
}

// Card grid click handling (delegated): play buttons + card navigation.
$("home-rows").addEventListener("click", (e) => handleCardClick(e));
$("drill-grid").addEventListener("click", (e) => handleCardClick(e));

function openGenre(name) {
  drill = { mode: "genre", path: [name] };
  albumState = null;
  $("home-hero").classList.add("hidden");
  $("home-rows").classList.add("hidden");
  $("album-view").classList.add("hidden");
  $("library-drill").classList.remove("hidden");
  renderDrill();
}

function handleCardClick(e) {
  // A cast button inside the card: don't navigate — let the global
  // data-act dispatcher (document-level) handle the cast action.
  if (e.target.closest("[data-act='cast'], [data-act='cast-pl']")) return;
  const chip = e.target.closest("[data-chip-genre]");
  if (chip) {
    openGenre(decodeURIComponent(chip.dataset.chipGenre));
    return;
  }
  const playBtn = e.target.closest("[data-play-ids]");
  if (playBtn) {
    e.stopPropagation();
    playIds(playBtn.dataset.playIds.split(",").filter(Boolean));
    return;
  }
  const plOpen = e.target.closest("[data-pl-open]");
  if (plOpen) {
    openPlaylistView(Number(plOpen.dataset.plOpen));
    MosaicRouter.go("/playlists");
    return;
  }
  const card = e.target.closest(".card[data-card]");
  if (!card || !card.dataset.card) return;
  const ci = card.dataset.card.indexOf(":");
  const kind = card.dataset.card.slice(0, ci);
  const raw = card.dataset.card.slice(ci + 1);
  const val = decodeURIComponent(raw || "");
  if (kind === "folder") {
    // folder card: drill one level deeper into this path
    const path = val.split(" / ");
    if (path.length >= 3) {
      // clicking a deep folder re-renders albums for it
      openDrill("folders", path);
    } else {
      openDrill("folders", path);
    }
  } else if (kind === "artist") {
    // artist card → that artist's albums
    openArtistAlbums(val);
  } else if (kind === "album") {
    const [artist, album] = val.split("¦");
    openAlbum(artist, album);
  }
}

function openArtistAlbums(artist) {
  const musik = library.collections.find((c) => c.name === "musik");
  const a = musik?.artists.find((x) => x.name === artist);
  if (!a) return;
  $("home-hero").classList.add("hidden");
  $("home-rows").classList.add("hidden");
  $("album-view").classList.add("hidden");
  $("library-drill").classList.remove("hidden");
  $("drill-crumb").innerHTML = `<button class="crumb" data-act-crumb="artists">Medien</button><span class="crumb-sep">/</span><button class="crumb" data-act-crumb="artists">Künstler</button><span class="crumb-sep">/</span><b>${esc(artist)}</b>`;
  $("drill-crumb").querySelectorAll("[data-act-crumb]").forEach((b) =>
    b.addEventListener("click", () => openDrill("artists", []))
  );
  $("drill-grid").innerHTML = a.albums
    .map((al) =>
      cardHtml({
        name: al.name || "(ohne Album)",
        sub: al.year || `${al.tracks.length} Titel`,
        art: artImgHtml(al.name || a.name, artSrcs(al.art_id, a.name, al.name)),
        play: al.tracks.map((t) => t.id).join(","),
        data: `album:${encodeURIComponent(a.name)}¦${encodeURIComponent(al.name)}`,
        cast: firstPlayableId(al.tracks),
      })
    )
    .join("");
}

// ── track file actions (⬇ download / 📤 share) ───────────────────────────
// Every library-track row carries a quiet icon pair to save the file to the
// device or share it as a file. The backend serves GET /dl/file/{track_id}
// (cookie-authenticated, same-origin), so a plain link/fetch just works — no
// Bearer header needed. The `download` attribute is a hint only; the server's
// Content-Disposition forces the save.
function trackFileButtons(track) {
  if (track == null || track.id == null) return "";
  const id = track.id;
  const title = esc(track.title || "");
  const artist = esc(track.artist || "");
  return (
    `<button class="act file-btn" data-act="track-dl" data-id="${id}" data-title="${title}" data-artist="${artist}" title="Als Datei herunterladen">⬇</button>` +
    `<button class="act file-btn" data-act="track-share" data-id="${id}" data-title="${title}" data-artist="${artist}" title="Teilen">📤</button>`
  );
}

// Fetch the track file as a Blob, returning null on any failure (network
// error or a non-2xx answer). Both the download and the share go through this
// so an unavailable file surfaces a toast instead of a silent dead click.
async function fetchTrackFile(track) {
  let res;
  try {
    res = await fetch("/dl/file/" + track.id);
  } catch {
    return null;
  }
  if (!res.ok) return null;
  const blob = await res.blob();
  const ext =
    blob.type === "audio/mpeg" ? "mp3"
    : blob.type === "audio/aac" || blob.type === "audio/x-m4a" ? "m4a"
    : blob.type === "audio/flac" ? "flac"
    : "mp3";
  const filename = ([track.artist, track.title].filter(Boolean).join(" - ") || "Titel") + "." + ext;
  return { blob, filename };
}

// Save a Blob to the device via an object URL. A blob: navigation is NOT
// intercepted by the service worker (unlike a bare <a href="/dl/file/..">),
// which is where the download click was dying silently.
function saveBlobToDevice(blob, filename) {
  const url = URL.createObjectURL(blob);
  const a = document.createElement("a");
  a.href = url;
  a.download = filename;
  document.body.appendChild(a);
  a.click();
  a.remove();
  setTimeout(() => URL.revokeObjectURL(url), 10000);
}

async function downloadTrackFile(track) {
  const f = await fetchTrackFile(track);
  if (!f) return toast("Datei nicht verfügbar", true);
  saveBlobToDevice(f.blob, f.filename);
}

async function shareTrackFile(track) {
  const f = await fetchTrackFile(track);
  if (!f) return toast("Datei nicht verfügbar", true);
  const file = new File([f.blob], f.filename, { type: f.blob.type });
  if (navigator.canShare && navigator.canShare({ files: [file] })) {
    try {
      await navigator.share({ files: [file], title: track.title });
    } catch (e) {
      if (e && e.name === "AbortError") return; // the user cancelled the share sheet
      throw e;
    }
  } else {
    saveBlobToDevice(f.blob, f.filename);
    toast("Teilen nicht verfügbar — Datei wird heruntergeladen.");
  }
}

// Bulk download (whole album / artist): fetch each track's file one at a time
// (a single blob in memory at once) and save it, so a long album doesn't hold
// hundreds of MB in RAM. The browser raises a one-time "download multiple
// files?" prompt on the second file — allow it and the rest proceed.
async function downloadTracks(tracks, label) {
  const todo = (tracks || []).filter((t) => t && t.id != null);
  if (!todo.length) return toast("Keine Titel zum Herunterladen", true);
  toast(`Lade „${label}“ herunter (${todo.length} Titel) …`);
  let ok = 0, fail = 0;
  for (const t of todo) {
    const f = await fetchTrackFile(t);
    if (f) { saveBlobToDevice(f.blob, f.filename); ok++; } else { fail++; }
    await new Promise((r) => setTimeout(r, 300));
  }
  toast(
    fail
      ? `„${label}“: ${ok}/${todo.length} heruntergeladen (${fail} fehlgeschlagen)`
      : `„${label}“ (${ok} Titel) heruntergeladen`,
    fail > 0
  );
}

// Capture phase so a row's own play/navigation handler (the rail queue row
// plays on click) never fires when a file button is pressed.
document.addEventListener(
  "click",
  (e) => {
    const b = e.target.closest("button[data-act='track-dl'], button[data-act='track-share']");
    if (!b) return;
    e.stopPropagation();
    const track = { id: Number(b.dataset.id), title: b.dataset.title || "", artist: b.dataset.artist || "" };
    if (b.dataset.act === "track-dl") downloadTrackFile(track);
    else shareTrackFile(track);
  },
  true
);

// ── browse actions (restored global dispatcher + album/playlist helpers) ──
document.addEventListener("click", async (e) => {
  const b = e.target.closest("button[data-act]");
  if (!b) return;
  const act = b.dataset.act;
  if (act === "play") playTrackId(Number(b.dataset.id));
  else if (act === "play-album") playContext(albumTracks(b.dataset.artist, b.dataset.album), Number(b.dataset.idx));
  else if (act === "cast") castTrackId(Number(b.dataset.id), b.dataset.title);
  else if (act === "cast-album") castTrackId(Number(b.dataset.id), b.dataset.title, albumTracks(b.dataset.artist, b.dataset.album), Number(b.dataset.idx));
  else if (act === "cast-pl") castPlaylistFirst(b.dataset.id, b.dataset.title);
  else if (act === "pladd") addTrackToPlaylist(Number(b.dataset.id));
  else if (act === "playall-ids") playIds(b.dataset.ids.split(",").filter(Boolean));
  else if (act === "playall-album") playAlbum(b.dataset.artist, b.dataset.album);
  else if (act === "pladd-album") addAlbumToPlaylist(b.dataset.artist, b.dataset.album);
  else if (act === "dl-album") downloadTracks(albumTracks(b.dataset.artist, b.dataset.album), b.dataset.album);
  else if (act === "t-off")
    saveOffline({ path: b.dataset.path, title: b.dataset.title, artist: b.dataset.artist });
  else if (act === "off-album") {
    const tracks = albumTracks(b.dataset.artist, b.dataset.album);
    if (!tracks.length) return;
    saveOfflineAlbum(tracks);
  }
  else if (act === "yt-dl") {
    const h = searchHits[Number(b.dataset.i)];
    queueYtItems([h], h.channel || $("yt-artist").value, $("yt-album").value || h.title);
  }
  else if (act === "yt-pl") {
    const h = searchHits[Number(b.dataset.i)];
    const sel = document.getElementById(`yt-pl-${b.dataset.i}`);
    addToPlaylist([{ kind: "youtube", url: h.url, title: h.title, artist: h.channel || "", album: "" }], sel ? sel.value : null, () =>
      toast(`„${h.title}“ zur Playlist hinzugefügt`));
  }
  else if (act === "pl-play") playPlItem(Number(b.dataset.pos));
  else if (act === "pl-del") delPlItem(Number(b.dataset.pos));
  else if (act === "pl-up") movePlItem(Number(b.dataset.pos), -1);
  else if (act === "pl-down") movePlItem(Number(b.dataset.pos), 1);
});

function albumTracks(artist, album) {
  return (
    library?.collections?.flatMap((c) => c.artists).find((a) => a.name === artist)?.albums.find((al) => al.name === album)?.tracks || []
  );
}

function playAlbum(artist, album) {
  const tracks = albumTracks(artist, album).filter((t) => t.playable !== false);
  playContext(tracks, 0);
}

async function addTrackToPlaylist(id) {
  const t = albumTracksAll().find((x) => x.id === id);
  if (!t) return;
  const sel = await promptPlaylist("Titel zur Playlist hinzufügen:");
  if (!sel) return;
  await addToPlaylist([{ kind: "track", track_id: id, title: t.title, artist: t.artist, album: t.album }], sel);
}

function albumTracksAll() {
  return (
    library?.collections?.flatMap((c) =>
      c.artists.flatMap((a) => a.albums.flatMap((al) => al.tracks))
    ) || []
  );
}

async function addAlbumToPlaylist(artist, album) {
  const items = albumTracks(artist, album).map((t) => ({
    kind: "track",
    track_id: t.id,
    title: t.title,
    artist: t.artist,
    album: t.album,
  }));
  const sel = await promptPlaylist(`Album „${album}“ zur Playlist hinzufügen:`);
  if (!sel) return;
  addToPlaylist(items, sel, () => toast(`${items.length} Titel zur Playlist hinzugefügt`));
}

function promptPlaylist(hint) {
  return new Promise((resolve) => {
    if (!playlistsCache.length) {
      toast("Erst eine Playlist erstellen (Tab Playlists)", true);
      return resolve(null);
    }
    $("pl-sheet-hint").textContent = hint;
    $("pl-sheet-list").innerHTML = playlistsCache
      .map(
        (p) =>
          `<button class="sheet-row" data-plid="${p.id}">${esc(p.name)}${p.is_mine ? "" : ` <span class="owner-chip">von ${esc(p.owner || "?")}</span>`}<span class="sheet-row-n muted">${(p.items || []).length}</span></button>`
      )
      .join("");
    const done = (id) => {
      $("pl-sheet").classList.add("hidden");
      document.querySelectorAll("#pl-sheet-list .sheet-row").forEach((b) => b.removeEventListener("click", onRow));
      resolve(id);
    };
    const onRow = (e) => done(Number(e.currentTarget.dataset.plid));
    document.querySelectorAll("#pl-sheet-list .sheet-row").forEach((b) => b.addEventListener("click", onRow));
    document.querySelectorAll("#pl-sheet [data-close]").forEach((b) => b.onclick = () => done(null));
    $("pl-sheet").classList.remove("hidden");
  });
}

// ── search ────────────────────────────────────────────────────────────────

// One library track row (play + playlist via the global data-act
// dispatcher, keyed by track id — the search's endless pages and the
// album track list share this renderer).
function trackRowHtml(t, albumCtx) {
  // albumCtx {artist, album, idx}: the row then plays/casts inside the WHOLE
  // album (so next/prev walks it); search rows pass nothing and stay single-track.
  const inAlbum = !!(albumCtx && albumCtx.artist != null && albumCtx.album != null);
  const aAttr = inAlbum
    ? ` data-artist="${esc(albumCtx.artist)}" data-album="${esc(albumCtx.album)}" data-idx="${albumCtx.idx}"`
    : "";
  return `
  <div class="t-row">
    <span class="t-no">${t.track_no ? esc(String(t.track_no).padStart(2, "0")) : ""}</span>
    <span class="t-title" title="${esc(t.title)}">${esc(t.title)}</span>
    <span class="t-meta muted">${esc(t.artist)}${t.album ? ` · ${esc(t.album)}` : ""}</span>
    <span class="t-dur">${fmtDur(Math.round((t.duration_ms || 0) / 1000))}</span>
    <span class="t-actions">
      <button class="act" data-act="${inAlbum ? "play-album" : "play"}" data-id="${t.id}"${aAttr} title="Abspielen">▶</button>
      <button class="act cast-btn" data-act="${inAlbum ? "cast-album" : "cast"}" data-id="${t.id}" data-title="${esc(t.title)}"${aAttr} title="Auf Google Home senden">📡</button>
      <button class="act" data-act="pladd" data-id="${t.id}" title="Zur Playlist">＋</button>
      ${trackFileButtons(t)}
    </span>
  </div>`;
}

$("search-mode").addEventListener("click", (e) => {
  const b = e.target.closest("button[data-mode]");
  if (!b) return;
  searchMode = b.dataset.mode;
  document.querySelectorAll("#search-mode button").forEach((x) => x.classList.remove("active"));
  b.classList.add("active");
  $("search-n").style.visibility = searchMode === "youtube" ? "visible" : "hidden";
});

// Endless search: pages of SEARCH_PAGE rows (the backend's old hard cap
// was 50); `searchTotal`/`searchCursor` track where the client is.
const SEARCH_PAGE = 100;
let searchTotal = 0;
let searchCursor = 0;
let searchLoading = false;
let searchObserver = null;

function searchSentinel(loading) {
  return `<div id="search-more" class="muted" style="padding:10px 0">${loading ? "Lade weitere Treffer …" : "Weiterscrollen lädt mehr …"}</div>`;
}

function armSearchObserver() {
  if (searchObserver) searchObserver.disconnect();
  const el = $("search-more");
  if (!el) return;
  searchObserver = new IntersectionObserver(
    (entries) => { if (entries.some((e) => e.isIntersecting)) loadMoreSearch(); },
    { rootMargin: "600px" }
  );
  searchObserver.observe(el);
}

async function loadMoreSearch() {
  if (searchLoading || searchMode !== "library") return;
  if (searchCursor >= searchTotal) return;
  const q = $("search-q").value.trim();
  if (!q) return;
  searchLoading = true;
  const el = $("search-more");
  if (el) el.textContent = "Lade weitere Treffer …";
  try {
    const r = await api(`/dl/library/search?q=${encodeURIComponent(q)}&limit=${SEARCH_PAGE}&offset=${searchCursor}`);
    const more = (r.tracks || []).map((t) => ({ ...t, _kind: "track" }));
    searchHits.push(...more);
    searchTotal = typeof r.total === "number" ? r.total : searchTotal;
    searchCursor += more.length;
    if (el) {
      if (more.length && searchCursor < searchTotal) {
        el.textContent = `${searchCursor} von ${searchTotal} Treffern — weiterscrollen lädt mehr …`;
      } else {
        el.textContent = searchTotal ? `Alle ${searchTotal} Treffer geladen.` : "";
        if (searchObserver) searchObserver.disconnect();
      }
    }
    // Append the rows before the sentinel (ids keep the row actions sane).
    if (more.length && el) {
      el.insertAdjacentHTML(
        "beforebegin",
        more.map((t) => trackRowHtml(t)).join("")
      );
    }
  } catch (err) {
    if (el) el.textContent = `Weitere Treffer nicht geladen: ${err.message}`;
  } finally {
    searchLoading = false;
  }
}

async function doSearch() {
  if (searchObserver) searchObserver.disconnect();
  const q = $("search-q").value.trim();
  if (!q) {
    $("search-results").innerHTML = `<p class="muted">Tippe oben in die Suchleiste — Titel, Künstler oder Album, z. B. „Oceans“.</p>`;
    return;
  }
  const box = $("search-results");
  box.innerHTML = `<p class="muted">Suche läuft …</p>`;
  $("yt-targets").classList.add("hidden");
  $("yt-add").disabled = true;
  const _all = $("yt-check-all");
  if (_all) { _all.checked = false; _all.indeterminate = false; }
  const _mk = $("yt-marked");
  if (_mk) _mk.textContent = "";
  try {
    if (searchMode === "library") {
      const r = await api(`/dl/library/search?q=${encodeURIComponent(q)}&limit=${SEARCH_PAGE}&offset=0`);
      searchHits = (r.tracks || []).map((t) => ({ ...t, _kind: "track" }));
      searchTotal = typeof r.total === "number" ? r.total : searchHits.length;
      searchCursor = searchHits.length;
      if (!searchHits.length) {
        box.innerHTML = `<p class="muted">Nichts gefunden.</p>`;
      } else {
        box.innerHTML =
          searchHits.map((t) => trackRowHtml(t)).join("") +
          (searchCursor < searchTotal
            ? searchSentinel(false)
            : `<div id="search-more" class="muted" style="padding:10px 0">Alle ${searchTotal} Treffer geladen.</div>`);
        if (searchCursor < searchTotal) armSearchObserver();
      }
    } else {
      const r = await api(`/dl/search?q=${encodeURIComponent(q)}&n=${$("search-n").value}`);
      searchHits = (r.hits || []).map((h) => ({ ...h, _kind: "youtube" }));
      box.innerHTML =
        searchHits.length === 0
          ? `<p class="muted">Keine Treffer.</p>`
          : searchHits
              .map(
                (h, i) => `
          <div class="t-row">
            <span class="t-no"></span>
            <span class="t-title" title="${esc(h.title)}">${esc(h.title)}</span>
            <span class="t-meta muted">${esc(h.channel || "")}</span>
            <span class="t-dur">${fmtDur(h.duration)}</span>
            <span class="t-actions">
              <button class="act" data-act="yt-dl" data-i="${i}" title="Herunterladen">⬇</button>
              <select class="pl-select" id="yt-pl-${i}" title="Zur Playlist">${playlistSelectHtml()}</select>
              <button class="act" data-act="yt-pl" data-i="${i}">＋</button>
            </span>
          </div>`
              )
              .join("");
      if (searchHits.length && !$("yt-artist").value && searchHits[0].channel) $("yt-artist").value = searchHits[0].channel;
    }
  } catch (err) {
    box.innerHTML = `<p class="error">${esc(err.message)}</p>`;
  }
}

$("search-q").addEventListener("keydown", (e) => e.key === "Enter" && doSearch());
$("search-q").addEventListener("focus", () => MosaicRouter.go("/search"));
$("search-mode").addEventListener("click", (e) => {
  if (e.target.closest("button[data-mode]")) MosaicRouter.go("/search");
});

// ── channel / playlist import by URL (sort applied server-side) ─────────
// YouTube removed the ?sort=p URL param, so "Beliebt/Neueste/Älteste" is
// chosen here and the adapter orders yt-dlp's flat list accordingly.
async function doYtImport() {
  const url = $("yt-url").value.trim();
  if (!/^https?:\/\//i.test(url)) return toast("Bitte eine YouTube-URL einfügen (https://…)", true);
  const sort = $("yt-sort").value;
  const mv = parseInt($("yt-min-views").value, 10) || 0;
  MosaicRouter.go("/search");
  const box = $("search-results");
  const btn = $("yt-import-btn");
  btn.disabled = true;
  box.innerHTML = `<p class="muted">Lade Kanal/Playlist … (alle Videos, kann ~10 s dauern)</p>`;
  try {
    let q = `/dl/playlist?url=${encodeURIComponent(url)}&sort=${encodeURIComponent(sort)}`;
    if (mv > 0) q += `&min_views=${mv}`;
    const r = await api(q);
    if (!r.ok) throw new Error(r.error || "Fehler beim Laden");
    searchHits = (r.hits || []).map((h) => ({ ...h, _kind: "youtube" }));
    const sortLabel =
      { popular: "Beliebte (meiste Views)", latest: "Neueste zuerst", default: "Standard", oldest: "Älteste zuerst" }[r.sort || sort] ||
      r.sort ||
      sort;
    const total = typeof r.total === "number" ? r.total : searchHits.length;
    const ofTotal = total !== searchHits.length ? ` von ${total}` : "";
    const minTxt = mv > 0 ? ` · ≥ ${fmtViews(mv)} Views` : "";
    const head = `<div class="muted" style="padding:2px 0"><b>${esc(r.channel || r.title)}</b> — ${searchHits.length}${ofTotal} Videos · ${esc(sortLabel)}${minTxt}</div>`;
    box.innerHTML =
      searchHits.length === 0
        ? `<p class="muted">Keine Videos gefunden.</p>`
        : head + searchHits.map((h, i) => ytImportRow(h, i)).join("");
    $("yt-targets").classList.remove("hidden");
    if (!$("yt-artist").value && r.channel) $("yt-artist").value = r.channel;
    if (!$("yt-album").value && r.title && r.title !== url) $("yt-album").value = r.title;
    updateYtMarked();
  } catch (err) {
    box.innerHTML = `<p class="error">${esc(err.message)}</p>`;
  } finally {
    btn.disabled = false;
  }
}

function updateYtMarked() {
  const checks = [...document.querySelectorAll("#search-results .hit-check")];
  const n = checks.filter((c) => c.checked).length;
  const total = checks.length;
  const marked = $("yt-marked");
  if (marked) marked.textContent = total ? `${n}/${total}` : "";
  const all = $("yt-check-all");
  if (all) {
    all.checked = total > 0 && n === total;
    all.indeterminate = n > 0 && n < total;
  }
  const add = $("yt-add");
  if (add) add.disabled = n === 0;
}

function ytImportRow(h, i) {
  const meta = [esc(h.channel || ""), h.view_count != null ? `${fmtViews(h.view_count)} Views` : ""].filter(Boolean).join(" · ");
  const metaTitle = h.view_count != null ? `${h.channel || ""} — ${h.view_count} Views` : h.channel || "";
  return `
  <div class="t-row">
    <span class="t-no"><input class="hit-check" type="checkbox" data-i="${i}" title="Markieren"></span>
    <span class="t-title" title="${esc(h.title)}">${esc(h.title)}</span>
    <span class="t-meta muted" title="${esc(metaTitle)}">${meta}</span>
    <span class="t-dur">${fmtDur(h.duration)}</span>
    <span class="t-actions">
      <button class="act" data-act="yt-dl" data-i="${i}" title="Herunterladen">⬇</button>
      <select class="pl-select" id="yt-pl-${i}" title="Zur Playlist">${playlistSelectHtml()}</select>
      <button class="act" data-act="yt-pl" data-i="${i}">＋</button>
    </span>
  </div>`;
}

function fmtViews(n) {
  if (n >= 1e6) return (n / 1e6).toFixed(n >= 1e7 ? 0 : 1).replace(/\.0$/, "") + " M";
  if (n >= 1e3) return (n / 1e3).toFixed(n >= 1e4 ? 0 : 1).replace(/\.0$/, "") + " k";
  return String(n);
}

$("yt-import-btn").addEventListener("click", doYtImport);
$("yt-url").addEventListener("keydown", (e) => e.key === "Enter" && doYtImport());
$("yt-check-all").addEventListener("change", () => {
  const on = $("yt-check-all").checked;
  document.querySelectorAll("#search-results .hit-check").forEach((c) => (c.checked = on));
  updateYtMarked();
});
$("search-results").addEventListener("change", (e) => {
  if (e.target && e.target.classList && e.target.classList.contains("hit-check")) updateYtMarked();
});

async function loadCollections() {
  const q = await api("/dl/queue").catch(() => ({ collections: [] }));
  collections = q.collections || [];
  const sel = $("yt-collection");
  if (sel) sel.innerHTML = collections.map((c) => `<option>${esc(c)}</option>`).join("");
}

async function queueYtItems(hits, artist, album) {
  const collection = $("yt-collection").value || collections[0];
  if (!collection) return toast("Keine Sammlung konfiguriert", true);
  const items = hits.map((h, i) => ({
    url: h.url,
    title: h.title,
    artist: artist || h.channel || "",
    album: album || "",
    collection,
    track: i + 1,
  }));
  try {
    const r = await dlMutate("/dl/queue", "POST", { items });
    if (!r.queued) {
      toast(`${items.length} in die Download-Warteschlange`);
      if (r.errors?.length) toast(r.errors.join(" "), true);
      refreshQueueNow();
    }
  } catch (err) {
    toast(err.message, true);
  }
}

$("yt-add").addEventListener("click", () => {
  const box = $("search-results");
  const checks = [...box.querySelectorAll(".hit-check:checked")].map((c) => Number(c.dataset.i));
  if (!checks.length) return toast("Nichts markiert", true);
  queueYtItems(checks.map((i) => searchHits[i]));
});

// ── playlists ─────────────────────────────────────────────────────────────

function setBadgeCount(el, n) {
  if (!el) return;
  el.textContent = String(n);
  el.classList.toggle("hidden", n === 0);
}

let toolsQueueCount = 0;
let toolsOfflineCount = 0;
function updateToolsCount() {
  const n = toolsQueueCount + toolsOfflineCount;
  setBadgeCount($("tools-count"), n);
  setBadgeCount($("bn-tools-count"), n);
}

async function loadPlaylists(openId = null) {
  try {
    const r = await api("/dl/playlists");
    playlistsCache = r.playlists || [];
  } catch {
    playlistsCache = [];
  }
  // The tab badge counts YOUR playlists (the shared section is on top).
  setBadgeCount($("pl-count"), playlistsCache.filter((p) => p.is_mine).length);
  setBadgeCount($("bn-pl-count"), playlistsCache.filter((p) => p.is_mine).length);
  if (openId) return openPlaylistView(openId);
  renderPlList();
}

function plCardHtml(p) {
  const shared = !!p.shared;
  return `
    <div class="pl-card" data-pl="${p.id}">
      <div class="pl-card-main">
        <div class="pl-card-name">${esc(p.name)}${p.is_mine ? "" : ` <span class="owner-chip">von ${esc(p.owner)}</span>`}</div>
        <div class="muted">${p.count} Titel${shared ? " · 👥 geteilt" : ""}${p.updated_at ? " · " + esc(p.updated_at) : ""}</div>
      </div>
      <button class="pl-card-cast cast-btn" data-act="cast-pl" data-id="${p.id}" data-title="${esc(p.name)}" title="Auf Google Home senden">📡</button>
      ${
        p.is_mine
          ? `<button class="share-toggle ${shared ? "on" : ""}" data-share="${p.id}" title="${shared ? "Teilen aufheben" : "Mit der Gruppe teilen"}">${shared ? "👥" : "👤"}</button>`
          : `<span class="share-mark" title="Mit der Gruppe geteilt">👥</span>`
      }
    </div>`;
}

function renderPlList() {
  const mine = playlistsCache.filter((p) => p.is_mine);
  const shared = playlistsCache.filter((p) => !p.is_mine);
  $("pl-mine").innerHTML = mine.length
    ? mine.map(plCardHtml).join("")
    : `<p class="empty">🎵 Noch keine Playlists. Oben einen Namen eingeben und „Erstellen“ — mit dem 👥-Knopf teilst du sie aktiv mit der Gruppe.</p>`;
  $("pl-shared-title").classList.toggle("hidden", shared.length === 0);
  $("pl-shared").innerHTML = shared.map(plCardHtml).join("");
  $("pl-list").classList.remove("hidden");
  $("pl-detail").classList.add("hidden");
}

async function openPlaylistView(id) {
  const r = await api(`/dl/playlists/${id}`);
  openPlaylist = r.playlist;
  $("pl-list").classList.add("hidden");
  $("pl-detail").classList.remove("hidden");
  $("pl-name").textContent = openPlaylist.name;
  const bits = [`${(openPlaylist.items || []).length} Titel`, `von ${openPlaylist.owner}`];
  if (openPlaylist.shared) bits.push("👥 mit der Gruppe geteilt");
  $("pl-meta").textContent = bits.join(" · ");
  $("pl-desc").textContent = openPlaylist.description || "";
  // Group members may play a shared playlist — editing stays with the owner.
  const canEdit = openPlaylist.is_mine || !isReadOnly();
  $("pl-edit-row").classList.toggle("hidden", !canEdit);
  $("pl-share-toggle").textContent = openPlaylist.shared ? "👤 Teilen aufheben" : "👥 Mit Gruppe teilen";
  renderPlItems(canEdit);
}

function renderPlItems(canEdit = true) {
  const box = $("pl-items");
  const items = openPlaylist?.items || [];
  if (!items.length) {
    box.innerHTML = `<p class="empty">📀 Leere Playlist — Titel über „Suche“ oder die Bibliothek hinzufügen.</p>`;
    return;
  }
  box.innerHTML = items
    .map(
      (it, i) => `
    <div class="pl-row ${it.missing ? "missing" : ""}">
      <span class="t-no">${i + 1}</span>
      <span class="t-title" title="${esc(it.title)}">${esc(it.title)}</span>
      <span class="t-meta muted">${esc(it.artist || "")}${it.album ? " · " + esc(it.album) : ""}${it.kind === "youtube" ? " · YouTube" : ""}${it.missing ? " · fehlt" : ""}</span>
      <span class="t-dur">${it.duration_ms ? fmtMs(it.duration_ms) : "–"}</span>
      <span class="t-actions">
        ${it.kind === "track" && it.playable !== false && !it.missing ? `<button class="act" data-act="pl-play" data-pos="${i}" title="Abspielen">▶</button>` : ""}
        ${it.kind === "track" && it.track_id != null && it.playable !== false && !it.missing ? `<button class="act cast-btn" data-act="cast" data-id="${it.track_id}" data-title="${esc(it.title)}" title="Auf Google Home senden">📡</button>` : ""}
        ${it.kind === "track" && it.track_id != null && it.playable !== false && !it.missing ? trackFileButtons({ id: it.track_id, title: it.title, artist: it.artist }) : ""}
        ${canEdit ? `
        <button class="act" data-act="pl-up" data-pos="${i}" title="Nach oben">↑</button>
        <button class="act" data-act="pl-down" data-pos="${i}" title="Nach unten">↓</button>
        <button class="act danger" data-act="pl-del" data-pos="${i}" title="Entfernen">✕</button>` : ""}
      </span>
    </div>`
    )
    .join("");
}

async function toggleShare(p) {
  const next = !p.shared;
  try {
    await api(`/dl/playlists/${p.id}/share`, { method: "POST", body: JSON.stringify({ shared: next }) });
    p.shared = next;
    toast(next ? `„${p.name}“ ist jetzt mit der Gruppe geteilt` : `Teilen von „${p.name}“ aufgehoben`);
    if (openPlaylist && openPlaylist.id === p.id) openPlaylistView(p.id);
    else renderPlList();
  } catch (e) {
    toast(e.message, true);
  }
}

function plPlayableTracks() {
  return (openPlaylist?.items || [])
    .filter((it) => it.kind === "track" && it.track_id != null && it.playable !== false && !it.missing)
    .map((it) => ({ id: it.track_id, title: it.title, artist: it.artist || "" }));
}

function playPlItem(pos) {
  const playable = plPlayableTracks();
  const it = openPlaylist.items[pos];
  if (it.kind !== "track") return toast("YouTube-Titel können nur heruntergeladen werden", true);
  const idx = playable.findIndex((p) => p.track_id === it.track_id);
  playContext(playable, Math.max(0, idx));
}

async function savePlItems(items) {
  await api(`/dl/playlists/${openPlaylist.id}/items`, {
    method: "PUT",
    body: JSON.stringify({ items: items.map((it) => ({ track_id: it.track_id, url: it.url, title: it.title, artist: it.artist, album: it.album })) }),
  });
  openPlaylist.items = items;
  renderPlItems();
}

function movePlItem(pos, dir) {
  const items = [...openPlaylist.items];
  const to = pos + dir;
  if (to < 0 || to >= items.length) return;
  [items[pos], items[to]] = [items[to], items[pos]];
  savePlItems(items);
}

async function delPlItem(pos) {
  const items = [...openPlaylist.items];
  items.splice(pos, 1);
  await savePlItems(items);
}

async function addToPlaylist(items, plId, done) {
  if (!plId) return;
  try {
    await api(`/dl/playlists/${plId}/items`, { method: "POST", body: JSON.stringify({ items }) });
    loadPlaylists();
    if (openPlaylist && openPlaylist.id === plId) openPlaylistView(plId);
    done && done();
  } catch (e) {
    toast(e.message, true);
  }
}

$("pl-list").addEventListener("click", (e) => {
  // A cast button inside the card: don't open the playlist — let the global
  // data-act dispatcher handle the cast action.
  if (e.target.closest("[data-act='cast-pl']")) return;
  const share = e.target.closest("[data-share]");
  if (share) {
    e.stopPropagation();
    const p = playlistsCache.find((x) => x.id === share.dataset.share);
    if (p) toggleShare(p);
    return;
  }
  const card = e.target.closest(".pl-card");
  if (card) openPlaylistView(card.dataset.pl).catch((err) => toast(`Playlist nicht geöffnet: ${err.message}`, true));
});

$("pl-share-toggle").addEventListener("click", () => {
  if (!openPlaylist) return;
  const p = { id: openPlaylist.id, name: openPlaylist.name, shared: openPlaylist.shared };
  toggleShare(p);
});

$("pl-new").addEventListener("click", async () => {
  const name = $("pl-new-name").value.trim();
  if (!name) return;
  try {
    const r = await dlMutate("/dl/playlists", "POST", { name });
    $("pl-new-name").value = "";
    await loadPlaylists(r.id);
  } catch (e) {
    toast(e.message, true);
  }
});

$("pl-back").addEventListener("click", () => loadPlaylists());

$("pl-play-all").addEventListener("click", () => {
  const playable = plPlayableTracks();
  if (!playable.length) return toast("Keine abspielbaren Bibliotheks-Titel in der Playlist", true);
  playContext(playable, 0);
});

$("pl-download-all").addEventListener("click", () => {
  const yt = (openPlaylist?.items || []).filter((it) => it.kind === "youtube");
  if (!yt.length) return toast("Keine YouTube-Titel in der Playlist", true);
  const collection = collections[0];
  if (!collection) return toast("Keine Sammlung konfiguriert", true);
  const items = yt.map((it, i) => ({
    url: it.url,
    title: it.title,
    artist: it.artist || openPlaylist.name,
    album: it.album || openPlaylist.name,
    collection,
    track: i + 1,
  }));
  dlMutate("/dl/queue", "POST", { items })
    .then((r) => {
      if (!r.queued) {
        toast(`${items.length} YouTube-Titel in die Download-Warteschlange`);
        if (r.errors?.length) toast(r.errors.join(" "), true);
        refreshQueueNow();
      }
    })
    .catch((e) => toast(e.message, true));
});

$("pl-delete").addEventListener("click", async () => {
  if (!confirm(`Playlist „${openPlaylist.name}“ löschen?`)) return;
  await api(`/dl/playlists/${openPlaylist.id}`, { method: "DELETE" });
  openPlaylist = null;
  loadPlaylists();
});

// ── queue (downloads) ─────────────────────────────────────────────────────

function renderQueue(items) {
  const table = $("queue-table");
  const empty = $("queue-empty");
  const running = items.filter((i) => i.status.status === "downloading").length;
  const pending = items.filter((i) => i.status.status === "queued").length;
  $("queue-state").textContent = running ? `1 läuft, ${pending} warten` : pending ? `${pending} in der Warteschlange` : items.length ? "Warteschlange leer" : "";
  const count = running + pending;
  toolsQueueCount = count;
  setBadgeCount($("queue-count"), count);
  updateToolsCount();
  if (!items.length) {
    table.classList.add("hidden");
    empty.classList.remove("hidden");
    return;
  }
  empty.classList.add("hidden");
  table.classList.remove("hidden");
  let n = 0;
  table.tBodies[0].innerHTML = items
    .map((it) => {
      n += 1;
      const st = it.status;
      let statusCell = `<span class="muted">Wartet</span>`;
      if (st.status === "downloading") {
        const pct = Math.round(st.progress ?? 0);
        statusCell = `<div class="prog"><div class="prog-bar" style="width:${pct}%"></div><span>${pct}%</span></div>`;
      } else if (st.status === "done") statusCell = `<span class="badge ok">Fertig</span>`;
      else if (st.status === "failed") statusCell = `<span class="badge err" title="${esc(st.error)}">Fehler</span>`;
      else if (st.status === "cancelled") statusCell = `<span class="muted">Abgebrochen</span>`;
      const active = st.status === "downloading" || st.status === "queued";
      const admin = window.__me?.role === "admin";
      return `<tr>
        <td class="muted">${it.track ?? n}</td>
        <td class="q-title" title="${esc(it.title)}">${esc(it.title)}</td>
        <td class="muted">${esc(it.artist)}${it.album ? " / " + esc(it.album) : ""}</td>
        <td class="muted">${esc(it.collection)}${admin && it.owner ? ` · <span title="Eigentümer">${esc(it.owner)}</span>` : ""}</td>
        <td>${statusCell}${st.status === "failed" ? `<div class="q-err">${esc(st.error)}</div>` : ""}</td>
        <td class="q-actions">
          ${active ? `<button class="ghost danger" data-act="q-cancel" data-id="${it.id}">Abbrechen</button>` : ""}
          ${!active ? `<button class="ghost" data-act="q-del" data-id="${it.id}">Entfernen</button>` : ""}
        </td>
      </tr>`;
    })
    .join("");
}

$("queue-table").addEventListener("click", async (e) => {
  const b = e.target.closest("button[data-act]");
  if (!b) return;
  try {
    if (b.dataset.act === "q-cancel") await dlMutate(`/dl/queue/${b.dataset.id}/cancel`, "POST");
    else await dlMutate(`/dl/queue/${b.dataset.id}`, "DELETE");
    if (!navigator.onLine) return; // offline: the replay refreshes the queue
    refreshQueueNow();
  } catch (err) {
    toast(err.message, true);
  }
});

$("queue-clear").addEventListener("click", async () => {
  const r = await api("/dl/queue/clear-done", { method: "POST" }).catch((e) => {
    toast(e.message, true);
    return null;
  });
  if (r) {
    toast(`${r.removed} entfernt`);
    refreshQueueNow();
  }
});

function refreshQueueNow() {
  // Power budget (spotifast L7): a hidden tab does no network polling — the
  // one background timer of the app scales with visibility, and catches up
  // immediately when it becomes visible again.
  if (document.hidden) return;
  api("/dl/queue")
    .then((q) => {
      collections = q.collections || collections;
      renderQueue(q.items || []);
    })
    .catch(() => {});
}

function startQueuePolling() {
  if (queueTimer) return;
  queueTimer = setInterval(refreshQueueNow, 2500);
  document.addEventListener("visibilitychange", () => {
    if (!document.hidden) refreshQueueNow();
  });
}

// ── youtube cookies ───────────────────────────────────────────────────────

async function refreshCookiesBadge() {
  const s = await api("/dl/cookies").catch(() => null);
  const b = $("cookie-badge");
  if (s?.present) {
    b.textContent = "YT-Sitzung: verbunden";
    b.className = "badge ok";
  } else {
    b.textContent = "YT-Sitzung: keine";
    b.className = "badge warn";
  }
}

async function refreshCookiesStatus() {
  const s = await api("/dl/cookies").catch(() => ({ present: false }));
  $("cookie-status").innerHTML = s.present
    ? `<span class="badge ok">Verbunden</span> <span class="muted">${s.youtube_lines ?? 0} YouTube-Cookies · aktualisiert ${esc(s.updated ?? "–")}</span>`
    : `<span class="badge warn">Keine Cookies</span> <span class="muted">Downloads laufen ohne deine Sitzung.</span>`;
}

$("cookie-upload").addEventListener("click", async () => {
  const f = $("cookie-file").files[0];
  if (!f) return toast("Zuerst eine cookies.txt wählen", true);
  try {
    await api("/dl/cookies", { method: "POST", body: await f.text(), headers: { "Content-Type": "text/plain" } });
    toast("YouTube-Sitzung verbunden");
    refreshCookiesStatus();
    refreshCookiesBadge();
  } catch (err) {
    toast(err.message, true);
  }
});

$("cookie-delete").addEventListener("click", async () => {
  try {
    await api("/dl/cookies", { method: "DELETE" });
    toast("Cookies entfernt");
    refreshCookiesStatus();
    refreshCookiesBadge();
  } catch (err) {
    toast(err.message, true);
  }
});

boot();


// ── free sound sources (search / preview / download) ─────────────────────
// Sources: Openverse (no key), Freesound + Pixabay (free API keys). The
// downloaded file lands in the `sounds` collection with license + source
// written into its tags.
let srcResults = [];
let srcPreviewAudio = null;
let srcPreviewUrl = null;

function stopSrcPreview() {
  if (srcPreviewAudio) { srcPreviewAudio.pause(); srcPreviewAudio.src = ""; }
  srcPreviewUrl = null;
}

async function loadSources() {
  const sel = $("src-source");
  if (sel.options.length) return;
  try {
    const r = await api("/dl/sources");
    sel.innerHTML = r.sources
      .map((x) => `<option value="${esc(x.name)}"${x.enabled ? "" : " disabled"}>${esc(x.name)}${x.enabled ? "" : " (Key fehlt)"}</option>`)
      .join("");
  } catch (e) {
    toast(e.message, true);
  }
}

function fmtDur(sec) {
  if (!sec) return "";
  const s = Math.round(sec);
  return `${Math.floor(s / 60)}:${String(s % 60).padStart(2, "0")}`;
}

function srcRowHtml(t, i) {
  return `
  <div class="pl-row">
    <span class="t-no"></span>
    <span class="t-title">${esc(t.title || "(unbetitelt)")}</span>
    <span class="t-meta muted">${esc(t.creator || "—")}${fmtDur(t.duration_sec) ? " · " + fmtDur(t.duration_sec) : ""} · <span class="lic" title="${esc(t.license || "")}">${esc(t.license || "?")}</span></span>
    <span class="t-dur"></span>
    <span class="t-actions">
      <button class="act" data-src-prev="${i}" title="Anhören">${srcPreviewUrl === (t.preview_url || t.url) ? "⏸" : "▶"}</button>
      <button class="act ghost" data-src-dl="${i}" title="In die Bibliothek laden">⤓ Laden</button>
    </span>
  </div>`;
}

async function doSourceSearch() {
  const q = $("src-q").value.trim();
  if (!q) return toast("Suchbegriff eingeben", true);
  stopSrcPreview();
  $("src-search").disabled = true;
  $("src-summary").textContent = "Suche läuft …";
  try {
    const r = await api(
      `/dl/sources/search?source=${encodeURIComponent($("src-source").value)}` +
      `&q=${encodeURIComponent(q)}` +
      `&license=${encodeURIComponent($("src-license").value)}`
    );
    srcResults = r.results || [];
    $("src-summary").textContent = srcResults.length
      ? `${r.total ?? srcResults.length} Treffer — ${srcResults.length} angezeigt`
      : "Keine Treffer.";
    $("src-results").innerHTML = srcResults.length
      ? srcResults.map(srcRowHtml).join("")
      : `<p class="muted">—</p>`;
  } catch (e) {
    $("src-summary").textContent = "";
    srcResults = [];
    toast(e.message, true);
  } finally {
    $("src-search").disabled = false;
  }
}

function toggleSrcPreview(i) {
  const t = srcResults[i];
  if (!t) return;
  const url = t.preview_url || t.url;
  if (!url) return;
  if (srcPreviewUrl === url && srcPreviewAudio && !srcPreviewAudio.paused) {
    srcPreviewAudio.pause();
    srcPreviewUrl = null;
  } else {
    if (!srcPreviewAudio) srcPreviewAudio = new Audio();
    srcPreviewAudio.src = url;
    srcPreviewAudio.play().catch((e) => toast("Vorschau fehlgeschlagen: " + e.message, true));
    srcPreviewUrl = url;
  }
  $("src-results").innerHTML = srcResults.map(srcRowHtml).join("");
}

async function srcDownload(i) {
  const t = srcResults[i];
  if (!t) return;
  if (!confirm(`„${t.title}“ (${t.license || "?"}) in die Bibliothek (Sounds) laden?`)) return;
  try {
    const r = await api("/dl/sources/download", {
      method: "POST",
      body: JSON.stringify({
        url: t.url,
        title: t.title,
        creator: t.creator || "",
        license: t.license || "",
        attribution: t.landing_url ? `Quelle: ${t.landing_url}` : "",
      }),
    });
    toast(`Geladen: ${t.title}`);
    loadLibrary();
  } catch (e) {
    toast(e.message, true);
  }
}

$("src-search").addEventListener("click", doSourceSearch);
$("src-q").addEventListener("keydown", (e) => { if (e.key === "Enter") doSourceSearch(); });
$("src-results").addEventListener("click", (e) => {
  const p = e.target.closest("button[data-src-prev]");
  if (p) return toggleSrcPreview(Number(p.dataset.srcPrev));
  const d = e.target.closest("button[data-src-dl]");
  if (d) return srcDownload(Number(d.dataset.srcDl));
});

// ── enrichment (Katalog: MusicBrainz + Cover Art Archive) ────────────────
// Fill missing album covers/years from the internet. Flow: plan (which
// albums lack art) → per-album lookup (MusicBrainz match + CAA image,
// cached server-side) → user selects → apply (embed into the files).
let enrichAlbums = [];   // [{key, artist, album, year, tracks, has_art, state, entry, selected}]
let enrichRunning = false;
let enrichStop = false;

async function refreshEnrichBadge() {
  try {
    const r = await api("/dl/enrich/plan?collection=musik");
    enrichAlbums = (r.albums || []).map((a) => ({ ...a, state: "idle", entry: null, selected: false }));
    const missing = enrichAlbums.filter((a) => !a.has_art).length;
    const el = $("enrich-count");
    if (el) {
      el.textContent = String(missing);
      el.classList.toggle("hidden", missing === 0);
    }
    if (currentTool === "enrich") renderEnrichList();
  } catch {
    /* badge stays empty */
  }
}

function renderEnrichList() {
  const list = $("enrich-list");
  if (!list) return;
  if (!enrichAlbums.length) {
    list.innerHTML = `<p class="muted">Noch keine Daten — „Alben analysieren“.</p>`;
    return;
  }
  list.innerHTML = enrichAlbums
    .map((a, i) => enrichRowHtml(a, i))
    .join("");
}

// The entry's usable image: the album cover, else the interpreter image
// (artist entries + albums without a cover).
function enrichEntryArt(a) {
  if (!a.entry) return null;
  if (a.entry.art_b64) return { b64: a.entry.art_b64, mime: a.entry.art_mime || "image/jpeg" };
  if (a.entry.art_artist_b64) return { b64: a.entry.art_artist_b64, mime: a.entry.art_artist_mime || "image/jpeg" };
  return null;
}

function enrichRowHtml(a, i) {
  const done = a.state === "done";
  const isArtist = a.kind === "artist" || !a.album;
  const label = isArtist ? a.artist : a.album;
  const img = done ? enrichEntryArt(a) : null;
  const hasArt = !!img;
  const art = img
    ? `<img class="en-art" src="data:${img.mime};base64,${img.b64}" alt="">`
    : `<div class="en-art none" style="background:${tileColor(label)}">${esc((label || "?").charAt(0).toUpperCase())}</div>`;
  let match;
  if (a.state === "busy") match = `<span class="muted">suche …</span>`;
  else if (done && a.entry && a.entry.found) {
    const src = a.entry.source === "itunes" ? "iTunes" : "MusicBrainz";
    match = `<span class="muted">${isArtist
      ? `Künstlerbild: ${esc(a.entry.release_artist || a.artist)} (${src})`
      : `${src}: ${esc(a.entry.release_title || a.album)}${a.entry.year ? " · " + esc(a.entry.year) : ""} <small>(${Number(a.entry.score || 0).toFixed(2)})`}</span>`;
  }
  else if (done) match = `<span class="muted">${esc((a.entry && a.entry.note) || "kein Treffer")}</span>`;
  else match = `<span class="muted">noch nicht gesucht</span>`;
  return `<div class="en-row">
    ${art}
    <div class="en-info">
      <b>${esc(label)}</b> <span class="muted">— ${isArtist ? `Künstlerbild · ${a.tracks} Titel ohne Album` : `${esc(a.artist)} · ${a.tracks} Titel`}</span>
      <div>${match}</div>
    </div>
    <div class="en-actions">
      <label class="chk en-sel"><input type="checkbox" data-en-sel="${i}" ${a.selected ? "checked" : ""} ${hasArt ? "" : "disabled"}> einbetten</label>
      <button class="ghost" data-en-lookup="${i}" ${enrichRunning ? "disabled" : ""} title="Erneut suchen">${done ? "↻" : "🔍"}</button>
    </div>
  </div>`;
}

async function doEnrichLookup(i) {
  const a = enrichAlbums[i];
  if (!a) return;
  a.state = "busy";
  renderEnrichList();
  try {
    const r = await api("/dl/enrich/lookup", {
      method: "POST",
      body: JSON.stringify({ collection: "musik", artist: a.artist, album: a.album, key: a.key, force: a.state === "done" }),
    });
    a.entry = r.entry;
    a.state = "done";
  } catch (e) {
    a.entry = { found: false, note: e.message };
    a.state = "done";
  }
  renderEnrichList();
}

$("enrich-scan").addEventListener("click", async () => {
  if (enrichRunning) return;
  enrichRunning = true;
  enrichStop = false;
  $("enrich-scan").disabled = true;
  $("enrich-stop").classList.remove("hidden");
  const todo = enrichAlbums.filter((a) => !a.has_art && a.state !== "done");
  $("enrich-progress").textContent = todo.length
    ? `Suche ${todo.length} Alben (≈1 Sekunde pro Album, MusicBrainz-Rate) …`
    : "Keine Alben ohne Cover mehr zu suchen.";
  for (let i = 0; i < todo.length; i++) {
    if (enrichStop) break;
    $("enrich-progress").textContent = `Suche ${i + 1}/${todo.length}: ${todo[i].album || todo[i].artist}`;
    await doEnrichLookup(enrichAlbums.indexOf(todo[i]));
    await new Promise((r) => setTimeout(r, 1200)); // server paces anyway; keep UI calm
  }
  $("enrich-progress").textContent = enrichStop ? "Gestoppt." : "Fertig — Auswahl unten übernehmen.";
  enrichRunning = false;
  $("enrich-scan").disabled = false;
  $("enrich-stop").classList.add("hidden");
});

$("enrich-stop").addEventListener("click", () => { enrichStop = true; });

$("enrich-apply").addEventListener("click", async () => {
  const keys = enrichAlbums.filter((a) => a.selected && enrichEntryArt(a)).map((a) => a.key);
  if (!keys.length) return toast("Kein Cover ausgewählt", true);
  if (!confirm(`Cover in ${keys.length} Album(e) in die Dateien einbetten (Jahr wird mitgeschrieben)?`)) return;
  const btn = $("enrich-apply");
  btn.disabled = true;
  try {
    const r = await api("/dl/enrich/apply", { method: "POST", body: JSON.stringify({ keys, update_year: true }) });
    toast(`Eingebettet: ${r.files} Datei(en) in ${r.applied} Album(en)` + (r.errors && r.errors.length ? ` — ${r.errors.length} Fehler` : ""));
    enrichAlbums.forEach((a) => { if (keys.includes(a.key)) { a.has_art = true; a.selected = false; } });
    btn.classList.add("hidden");
    refreshEnrichBadge();
    loadLibrary();
  } catch (e) {
    toast(e.message, true);
  } finally {
    btn.disabled = false;
  }
});

$("enrich-list").addEventListener("click", (e) => {
  const l = e.target.closest("[data-en-lookup]");
  if (l && !enrichRunning) return doEnrichLookup(Number(l.dataset.enLookup));
});

$("enrich-list").addEventListener("change", (e) => {
  const c = e.target.closest("[data-en-sel]");
  if (!c) return;
  enrichAlbums[Number(c.dataset.enSel)].selected = c.checked;
  const n = enrichAlbums.filter((a) => a.selected && enrichEntryArt(a)).length;
  $("enrich-apply").classList.toggle("hidden", n === 0);
});

// keep --topbar-h in sync so the sticky album toolbar pins below the topbar
function syncTopbarH() {
  const t = document.querySelector(".topbar");
  document.documentElement.style.setProperty("--topbar-h", (t ? t.offsetHeight : 0) + "px");
}
window.addEventListener("resize", syncTopbarH);
window.addEventListener("load", syncTopbarH);
syncTopbarH();
