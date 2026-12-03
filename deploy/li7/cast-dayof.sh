#!/bin/bash
# Day-of Google Home Speaker wiring: pin the speakers + enable Cast, roll the pod.
# Run ON li7 (needs kubectl + cluster access). No image rebuild needed — the
# adapter reads ARIA_CAST_* from the environment (config.rs apply_env overrides
# the baked config.toml), so this is a live env change + rollout only.
#
# Usage:
#   cast-dayof.sh <pins> [cast-url]   # pin + enable + verify
#   cast-dayof.sh --disable           # remove ARIA_CAST_* + roll back
#
#   <pins>      comma-separated speaker pins:
#                 "Wohnzimmer=192.168.11.81:8009,Schlaffzimmer=192.168.11.82:8009"
#               A bare "192.168.11.81:8009" also works (name = the address).
#               The FIRST pin is the voice default ("Hey Google, frage Aria,
#               spiel …"); all pins are selectable in the web 📡 picker.
#               Speaker IPs: Google Home app -> device details, or the
#               router's client list. Port 8009 is assumed.
#   [cast-url]  what the SPEAKERS fetch the stream from. Default: li7's LAN
#               NodePort (plain HTTP; the public URL 308->HTTPS + cert-mismatch
#               for bare-IP pulls).
#
# Optional: set ARIA_DAYOF_JWT=<web login token> to print the discovered device
# list at the end (otherwise just use the web UI, where you're already logged in).
#
# NOTE: `set env deploy/aria` rolls the WHOLE pod (brain + adapter sidecar), not
# just the adapter. The brain's startupProbe (60 x 10 s) covers the cold-boot
# indexing grace, so the rollout status waits are expected.
set -euo pipefail

NS=aria
DEPLOY=aria
LAN_NODEPORT_URL="http://192.168.11.63:31890"

command -v kubectl >/dev/null 2>&1 || { echo "error: kubectl not found on PATH" >&2; exit 1; }
kubectl -n "$NS" get "deploy/$DEPLOY" >/dev/null 2>&1 || {
  echo "error: deployment '$NS/$DEPLOY' not found — is kubectl pointed at the right cluster?" >&2
  exit 1
}
echo "=== current pods (baseline, before any change) ==="
kubectl -n "$NS" get pods --no-headers

if [ "${1:-}" = "--disable" ]; then
  echo "=== disabling Cast (removing ARIA_CAST_* env) ==="
  kubectl -n "$NS" set env "deploy/$DEPLOY" \
    ARIA_CAST_ENABLED- ARIA_CAST_DEVICE- ARIA_CAST_URL-
  kubectl -n "$NS" rollout status "deploy/$DEPLOY" --timeout=480s
  kubectl -n "$NS" get pods
  echo "Cast disabled. The web 📡 picker will report 'not configured' again."
  exit 0
fi

PINS="${1:?usage: cast-dayof.sh <pins> [cast-url]   (or --disable)}"
URL="${2:-$LAN_NODEPORT_URL}"

IFS=',' read -r -a ENTRIES <<< "$PINS"
for e in "${ENTRIES[@]}"; do
  e="${e#"${e%%[![:space:]]*}"}"
  e="${e%"${e##*[![:space:]]}"}"
  [ -n "$e" ] || { echo "error: empty pin entry in '$PINS'" >&2; exit 1; }
  case "$e" in
    *=*)
      ADDR="${e#*=}"
      echo "$ADDR" | grep -Eq '^([0-9]{1,3}\.){3}[0-9]{1,3}:[0-9]+$' || {
        echo "error: named pin '$e' — address part must be ip:port (got '$ADDR')" >&2; exit 1; }
      ;;
    *)
      echo "$e" | grep -Eq '^([0-9]{1,3}\.){3}[0-9]{1,3}:[0-9]+$' || {
        echo "error: pin '$e' — use Name=ip:port or ip:port" >&2; exit 1; }
      ;;
  esac
done

echo "=== expose adapter on the LAN NodePort (idempotent) ==="
kubectl apply -f "$(dirname "$0")/cast-lan-svc.yaml"

echo "=== pin speakers ($PINS) + enable Cast (stream URL: $URL) ==="
kubectl -n "$NS" set env "deploy/$DEPLOY" \
  "ARIA_CAST_ENABLED=1" \
  "ARIA_CAST_DEVICE=${PINS}" \
  "ARIA_CAST_URL=${URL}"

echo "=== rollout (whole pod: brain + adapter) ==="
kubectl -n "$NS" rollout status "deploy/$DEPLOY" --timeout=480s
kubectl -n "$NS" get pods

echo
echo "=== verify discovery (GET /dl/cast/devices) ==="
if [ -n "${ARIA_DAYOF_JWT:-}" ]; then
  curl -fsSk --resolve aria.eisler-systems.de:443:127.0.0.1 \
    -H "Authorization: Bearer $ARIA_DAYOF_JWT" \
    https://aria.eisler-systems.de/dl/cast/devices
  echo
  echo "(each pinned speaker should appear above under the name you gave it)"
else
  echo "(ARIA_DAYOF_JWT not set — skip the API check and use the web UI below.)"
fi

echo
echo "=== test end-to-end (web UI) ==="
echo "Play any track, then tap the 📡 cast button in the player. Each pinned"
echo "speaker should appear in the picker under its name. Pick a room -> the"
echo "current track plays there. Voice (once Dialogflow is set up) plays on the"
echo "FIRST pin."
