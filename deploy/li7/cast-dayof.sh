#!/bin/bash
# Day-of Google Home Speaker wiring: pin the speaker + enable Cast, roll the pod.
# Run ON li7 (needs kubectl + cluster access). No image rebuild needed — the
# adapter reads ARIA_CAST_* from the environment (config.rs apply_env overrides
# the baked config.toml), so this is a live env change + rollout only.
#
# Usage:
#   cast-dayof.sh <speaker-ip> [cast-url]   # pin + enable + verify
#   cast-dayof.sh --disable                 # remove ARIA_CAST_* + roll back
#
#   <speaker-ip>  the Google Home Speaker's LAN IP (Google Home app -> device
#                 details, or the router's client list). Port 8009 is assumed.
#   [cast-url]    what the SPEAKER fetches the stream from (default: the public
#                 URL). Use li7's LAN IP if the speaker can reach it directly.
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

IP="${1:?usage: cast-dayof.sh <speaker-ip> [cast-url]   (or --disable)}"
URL="${2:-https://aria.eisler-systems.de}"

if ! echo "$IP" | grep -Eq '^([0-9]{1,3}\.){3}[0-9]{1,3}$'; then
  echo "error: '$IP' does not look like an IPv4 address" >&2
  exit 1
fi

echo "=== pin speaker $IP:8009 + enable Cast (stream URL: $URL) ==="
kubectl -n "$NS" set env "deploy/$DEPLOY" \
  "ARIA_CAST_ENABLED=1" \
  "ARIA_CAST_DEVICE=${IP}:8009" \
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
  echo "(your speaker's name should appear above; before pinning it said 'no device')"
else
  echo "(ARIA_DAYOF_JWT not set — skip the API check and use the web UI below.)"
fi

echo
echo "=== test end-to-end (web UI) ==="
echo "Play any track, then tap the 📡 cast button in the player. Your speaker"
echo "should now appear in the picker (before it said 'no device'). Pick it ->"
echo "the current track plays on the speaker."
