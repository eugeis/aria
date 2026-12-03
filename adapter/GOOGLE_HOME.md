# Google Home (2026) integration — setup

Aria works with a Google Home speaker alongside Alexa, in two independent parts:

1. **Play-on-speaker (Cast)** — Aria streams its music to the speaker over your
   LAN. No Google account needed. *Enable in config; test from the web UI.*
2. **Voice control (Dialogflow action)** — "Hey Google, …" drives Aria the way
   "Alexa, …" does. *Needs a Google Cloud project (you create it once).*

The code is all deployed; this doc is the one-time setup.

---

## Day-of checklist (start here)

Cast and voice are independent. Do **A** first — it works in ~2 minutes and needs
no Google account. Do **B** whenever, for voice control.

**A. Cast — play Aria on the speakers (~2 min)**
1. Speakers on the same LAN as li7, powered on (show up in the Google Home app).
2. Get their LAN IPs — Google Home app → device details, or the router's
   client list (a port-8009 sweep of the subnet also finds them).
3. On li7:
   `deploy/li7/cast-dayof.sh "Wohnzimmer=<ip>:8009,Schlaffzimmer=<ip>:8009"`
   (preflights the cluster, exposes the LAN NodePort, pins both speakers,
   enables Cast, rolls the pod, verifies). First pin = voice default.
4. Web player: play a track → tap **📡** → pick a room → it plays there.
   - Picker empty → **1c** (pins must be `Name=ip:8009` on this network).

**B. Voice — "Hey Google, frage Aria, …" (one-time, ~15 min)**
1. **2a** — GCP project + enable the Dialogflow API.
2. **2b** — Create a Dialogflow ES agent (German) → *Import*
   `GOOGLE_DIALOGFLOW_AGENT.json` (pre-creates every intent incl. the fallback).
   Import hiccup? Build the intents from the table in **2b** — it's authoritative.
3. **2b** — Fulfillment → check *Webhook* → `https://aria.eisler-systems.de/google`.
4. **2b** — Assistant → enable the conversational action, name it **Aria**.
5. **2c** — Create the OAuth client ID → on li7:
   `kubectl -n aria set env deploy/aria ARIA_GOOGLE_CLIENT_ID=<client-id>` (rolls the pod).
6. **2d** — *Publish* the agent.
7. Test: *"Hey Google, frage Aria, spiel Queen"* → casts ·
   *"Hey Google, frage Aria, was sagt Psalm 23"* → answers.

---

## 1. Play-on-speaker (Cast) — local, no Google account

Aria discovers `_google-cast` devices on the LAN (or uses a pinned one), opens
the device's WebSocket, and sends `launch` + `media.LoadMediaById` pointing at
one of its own `/stream/{token}` URLs.

### 1a. Enable it

On the adapter (env in the pod, or `[cast]` in `config.toml`):

```
ARIA_CAST_ENABLED=1
ARIA_CAST_URL=http://192.168.11.63:31890   # what the SPEAKERS pull (li7 LAN NodePort, plain HTTP)
# pin the speakers instead of auto-discover (the reliable path on k3s, see 1c):
ARIA_CAST_DEVICE="Wohnzimmer=192.168.11.81:8009,Schlaffzimmer=192.168.11.82:8009"
```

`ARIA_CAST_DEVICE` is a comma list of `Name=ip:port` pins (a bare `ip:port`
works too). The **first pin is the voice default** — "Hey Google, frage Aria,
spiel …" plays there. Every pin also shows up in the web 📡 picker, so the
web UI can cast to any room.

`ARIA_CAST_URL` must be reachable **from the speakers**. On this network the
plain-HTTP NodePort is the reliable choice: `http://192.168.11.63` 308→HTTPS
and `https://192.168.11.63` has no cert for the bare IP. The public
`https://aria.eisler-systems.de` works too (hairpins through the FritzBox).
The NodePort service is `deploy/li7/cast-lan-svc.yaml`.

**Day-of, one command** (run on li7; the adapter runs as the `aria-ask`
sidecar of the `aria` deployment and reads `ARIA_CAST_*` from the environment
— so no image rebuild, just an env change + rollout):

```
deploy/li7/cast-dayof.sh "Wohnzimmer=192.168.11.81:8009,Schlaffzimmer=192.168.11.82:8009"
deploy/li7/cast-dayof.sh "Wohnzimmer=192.168.11.81:8009" http://<other-stream-url>
deploy/li7/cast-dayof.sh --disable
```

Find the speakers' LAN IPs in the Google Home app (device details) or your
router's client list (a port-8009 sweep of the subnet also finds them).
Pinning `ARIA_CAST_DEVICE` makes mDNS discovery unnecessary — the reliable
path on k3s (see 1c).

What the script does, or run by hand:

```
kubectl apply -f deploy/li7/cast-lan-svc.yaml
kubectl -n aria set env deploy/aria \
  ARIA_CAST_ENABLED=1 \
  ARIA_CAST_URL="http://192.168.11.63:31890" \
  ARIA_CAST_DEVICE="Wohnzimmer=192.168.11.81:8009,Schlaffzimmer=192.168.11.82:8009"
kubectl -n aria rollout status deploy/aria   # rolls the whole pod (brain + adapter)
```

### 1b. Test it — three ways, easiest first

1. **The web UI (no Google account, no Dialogflow).** Play any track in the
   Aria web player, then tap the **📡 cast button** in the player controls.
   The first tap opens a device picker (the speakers on the LAN); pick your
   speaker and the current track casts to it. The choice is remembered per
   browser, so later casts are one tap. This is the fastest end-to-end check.
2. **The API** (browser `/dl` login required):
   - `GET /dl/cast/devices` — list the speakers on the LAN (names + addresses).
   - `POST /dl/cast` `{ "track_id": 123, "device": "…?" }` — play a library track.
3. **Voice** (once part 2 is set up): "Hey Google, frage Aria, spiel Queen".

### 1c. Networking (k3s)

The adapter runs in a pod on the overlay network (`10.42.x.x`), which is
*not* L2 with the LAN — mDNS discovery from the pod sees nothing (verified
with real speakers on `192.168.11.0/24`: li7 sees them, the pod does not).
So the reliable setup is:

- **Pin the speakers** (`ARIA_CAST_DEVICE="Room=ip:8009,…"`) — the pod's
  egress reaches LAN IPs (masqueraded via the host), and the device picker
  merges the configured pins into the list, so no mDNS is needed at all.
- **Stream URL = the LAN NodePort** (`http://192.168.11.63:31890`, see 1a):
  plain HTTP, no cert, no redirect. The public
  `https://aria.eisler-systems.de` works too (hairpins through the FritzBox)
  if a speaker ever has to pull from outside the LAN.

---

## 2. Voice control (Dialogflow conversational action) — one-time

The action name is **"Aria"**, so the invocation is:

> **"Hey Google, frage Aria, …"** / **"Hey Google, talk to Aria, …"**

### 2a. Google Cloud project
1. https://console.cloud.google.com → new project (e.g. `aria-action`).
2. **APIs & Services → Library**: enable **Dialogflow API** (and Dialogflow
   Fulfillment if prompted).

### 2b. The agent (Dialogflow ES)
1. https://console.dialogflow.com → your project → **Create Agent** → type
   **Dialogflow ES** → locale **German** (or English).
2. **(Fast path, optional)** Intents → **Import** → upload
   `adapter/GOOGLE_DIALOGFLOW_AGENT.json` — it pre-creates all the intents
   below. If the import errors on any field, skip it and create the intents
   from the table; the table is authoritative.
3. **Fulfillment** tab → check **Webhook** → set
   `https://aria.eisler-systems.de/google` → (leave "Webhook for streaming"
   off).
4. **Assistant** tab → enable the **conversational action**, set the action
   name to **Aria** (this is what makes "Hey Google, frage Aria" work).
5. **Intents**: the adapter matches by intent name *or* by transcript
   fallback, so even a minimal setup works. For the most reliable controls,
   make sure these intents exist (each routes to the webhook):

   | Intent name | Training phrases (DE) | Slots |
   |---|---|---|
   | `PlayMusicIntent` | „spiel $query$“, „spiele $query$“, „play $query$“ | `query` (free text) |
   | `AskIntent` | „frage $utterance$“, „was sagt $utterance$“ | `utterance` (free text) |
   | `PlayIntent` | „resumiere“, „mach weiter“, „spiel weiter“ | — |
   | `PauseIntent` | „pause“, „pausiere“ | — |
   | `StopIntent` | „stopp“, „stop“, „beende“ | — |
   | `NextIntent` | „weiter“, „nächster titel“ | — |
   | `PreviousIntent` | „zurück“, „vorheriger titel“ | — |
   | `ShuffleIntent` | „zufall“, „shuffle“ | — |
   | `RepeatIntent` | „wiederholen“, „repeat“ | — |
   | `HelpIntent` | „hilfe“, „was kannst du“ | — |

    Plus the built-in **Default Fallback Intent** (routes to the webhook) — it
    catches everything else and hands the raw transcript to the adapter, which
    classifies play-vs-ask itself. The import above already enables its webhook;
    verify: Intents → *Default Fallback Intent* → Fulfillment → *Webhook* checked.

### 2c. OAuth (so the webhook can verify the request)
1. **APIs & Services → OAuth consent screen**: configure (External, your email).
2. **Credentials → Create OAuth client ID → Web application**: add
   `https://console.dialogflow.com` to authorized origins.
3. In the action, **set up OAuth**: authorized scopes **View your email address**
   (or "basic profile"); paste the **Client ID** into the action's OAuth field.
4. Copy that **Client ID** and set it on the adapter (on li7; this rolls the pod):
     ```
     kubectl -n aria set env deploy/aria \
       ARIA_GOOGLE_CLIENT_ID=1234567890-xxxxxxxx.apps.googleusercontent.com
     ```
    The webhook rejects any token whose `aud` ≠ this client id (verified against
    Google's `tokeninfo`). Until it's set, `POST /google` answers **503**
    (not configured) — the endpoint is never open.

### 2d. Publish
Dialogflow console → **Publish** the agent. Then on the speaker:
> **"Hey Google, frage Aria, spiel Queen"** → Aria resolves it in your
> library and **casts it to the speaker**.
> **"Hey Google, frage Aria, was sagt Psalm 23"** → Aria answers by voice.

---

## Notes / limits (v1)
- Voice: **play** (track/album/artist/genre/radio), **resume**, **pause**,
  **stop**, **ask**, **help** all work. **next / previous / shuffle / repeat**
  reply "not yet via Google Home" (they need the speaker's queue state).
- Play resolves against **your library** (the same engine the Alexa skill
  uses), then Casts to the speaker. It does not search YouTube for voice
  (that's the web UI).
- Multiple speakers: pin as many as you like
  (`"Wohnzimmer=ip:8009,Schlaffzimmer=ip:8009"`). The web 📡 picker targets
  any of them; voice plays on the **first** pin. Simultaneous
  different-per-room playback (true multi-room) is a follow-up.
