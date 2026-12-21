#!/bin/bash
# Add-on entrypoint: refresh yt-dlp, then hand over to the cast receiver.
#
# The receiver plays the YouTube Music inputs of the PipeWire Audio Router add-on,
# straight into the router's own PipeWire graph through the socket the router shares
# in /share (receiver/routerinputs.js, receiver/routeraudio.js). So there is no
# PipeWire of our own here any more, no RTP sink and no stream options: the inputs —
# their names, their auto-stop — are configured on the router's Sources page.
set -euo pipefail

# --- options ----------------------------------------------------------------
# The router add-on has no options at all, so there is no bashio in this image
# family; python3 is here for the yt-dlp venv anyway, so it does the parsing.
# `get` prints the value or the supplied default when absent/null/empty.
opt() {
  python3 - "$1" "${2-}" <<'PY'
import json, sys
key, default = sys.argv[1], sys.argv[2] if len(sys.argv) > 2 else ""
try:
    with open("/data/options.json") as f:
        value = json.load(f).get(key)
except (OSError, ValueError):
    value = None
if value is None or value == "":
    value = default
# JSON booleans arrive as Python bools, and printing those yields "True"/"False"
# — which no shell comparison against "true" ever matches. That silently disabled
# metadata reporting on the first deploy despite the option defaulting to true.
if isinstance(value, bool):
    value = "true" if value else "false"
print(value)
PY
}

# Only read to hand the streams this add-on used to run over to the router, once
# (receiver/routerinputs.js `handOver`): the first stream from these options, one
# more per `extra_streams` entry, each with the RTP port the router received it on.
DEVICE_NAME="$(opt device_name "Musik (Home Assistant)")"
RTP_PORT="$(opt rtp_port 46002)"
DIAL_PORT="$(opt dial_port 8098)"
CONTROL_PORT="$(opt control_port 8094)"
CIPHER_URL="$(opt cipher_url)"
# `none`/`off`/`false` disable remote solving explicitly, matching the Pi's
# `--cipher-url none`. Worth having even though the default is now empty: a value that
# was saved once stays in the user's options, and typing a word is a reliable way to
# override it — clearing the field only removes the key, which is how the old default
# kept coming back.
case "$(printf '%s' "$CIPHER_URL" | tr '[:upper:]' '[:lower:]')" in
  none|off|false|disabled) CIPHER_URL="" ;;
esac
POT_URL="$(opt pot_provider_url)"
BIND_ADDRESS="$(opt bind_address)"
AUDIO_CACHE_MB="$(opt audio_cache_mb 1024)"
LOG_LEVEL="$(opt log_level info)"

echo "[run] YouTube Music receiver ${ADDON_VERSION:-dev}: plays the audio router's YouTube Music inputs, admin page on :8097"

# --- the streams of before ---------------------------------------------------
# What the options described before the inputs moved to the router. The receiver hands
# them over the first time it runs without an inputs.json, and ignores them after. Only
# for an install that ran the RTP version — its saved options still hold `rtp_port` or
# `device_name`; a fresh install has neither, and starts with no input at all.
if python3 -c 'import json, sys; d = json.load(open("/data/options.json")); sys.exit(0 if ("rtp_port" in d or "device_name" in d) else 1)' 2>/dev/null; then
  export YTCR_LEGACY_STREAMS="$(python3 /streams.py json "$DEVICE_NAME" "$RTP_PORT" "$DIAL_PORT" "$CONTROL_PORT")"
fi

# --- resolver freshness -----------------------------------------------------
# YouTube breaks yt-dlp extractors on its own schedule, so refresh at boot rather
# than only at image build. In the foreground, before the receiver starts: run in
# parallel it raced the resolver daemon's import of yt-dlp — on 2026-12-06 a new
# release was half installed when the daemon imported it (`No module named
# 'yt_dlp.aes'`) — and a version installed later only reached the daemon on the
# next restart anyway. Bounded, so an unreachable PyPI delays the start by 90 s at
# most; the receiver also upgrades once a day (receiver/ytdlpupdate.js).
if timeout 90 /opt/ytdlp/bin/pip install --quiet --disable-pip-version-check --upgrade \
    yt-dlp yt-dlp-ejs yt-dlp-remote-cipher bgutil-ytdlp-pot-provider 2>/dev/null; then
  echo "[run] yt-dlp refreshed: $(/opt/ytdlp/bin/yt-dlp --version)"
else
  echo "[run] yt-dlp refresh failed (offline?) — using the version installed: $(/opt/ytdlp/bin/yt-dlp --version)"
fi

# --- receiver ---------------------------------------------------------------
# The router lists the inputs to run, and each one's mpv plays into its graph.
export YTCR_ROUTER_INPUTS=1
# The players' own runtime directory (their IPC sockets). Not the router's PipeWire,
# which each mpv reaches through PIPEWIRE_REMOTE (receiver/index.js).
export XDG_RUNTIME_DIR=/run/ytmusic
mkdir -p "$XDG_RUNTIME_DIR"
chmod 700 "$XDG_RUNTIME_DIR"
export YTCR_YTDL_PATH=/opt/ytdlp/bin/yt-dlp
# node here, not quickjs: this image has node 22, which yt-dlp accepts (and which
# is ~4x faster than quickjs at the challenge). The armv7 Pi cannot, hence its
# different setting.
export YTCR_JS_RUNTIME=node
# Persisted in /data: the cookie jar is a live credential yt-dlp rewrites as
# cookies rotate, and node-persist keeps the DIAL identity next to it so the phone
# recognises the same device across restarts.
export YTCR_COOKIES=/data/cookies.txt
# yt-dlp's own on-disk cache, in /data so it survives container restarts and image
# updates. It holds the extracted signature functions and the downloaded ejs
# challenge-solver scripts — the part of a cold resolve that a *restart* would
# otherwise re-pay. The default (~/.cache/yt-dlp) is neither persistent here nor
# reliably writable.
export YTCR_YTDLP_CACHE_DIR=/data/yt-dlp-cache
export YTCR_LOG_LEVEL="$LOG_LEVEL"
[ -n "$CIPHER_URL" ] && export YTCR_CIPHER_URL="$CIPHER_URL"
[ -n "$POT_URL" ] && export YTCR_POT_URL="$POT_URL"
[ -n "$BIND_ADDRESS" ] && export YTCR_BIND_ADDRESS="$BIND_ADDRESS"
# The router add-on shares this host's network namespace, so its API is local: where
# the inputs are listed, and where each one reports what it plays.
export YTCR_ADDON_HOST=127.0.0.1
export YTCR_ADDON_API_PORT=8099

# Each input's control API (receiver/control.js): Home Assistant's play/pause/skip,
# playlists and browsing. Loopback, because everything that calls it — Home Assistant
# core and the router it announces itself to — runs on this host, and it has no
# authentication. Its port is the input's own (receiver/routerinputs.js).

# Played songs on disk (receiver/audiocache.js), in /data so they survive restarts and
# image updates; config.yaml's backup_exclude keeps them out of backups.
export YTCR_AUDIO_CACHE_DIR=/data/audio-cache
export YTCR_AUDIO_CACHE_MB="$AUDIO_CACHE_MB"
export YTCR_CONTROL_BIND=127.0.0.1

# The admin page (receiver/admin.js). This port MUST equal `ingress_port` in
# config.yaml — with host networking Supervisor proxies ingress straight to it, and a
# mismatch means a sidebar panel that loads nothing. Deliberately neither 8098 (this
# add-on's DIAL server) nor 8099 (the router's API), both already on this host.
export YTCR_ADMIN_PORT=8097
# The boot refresh above covers a restart; this covers the weeks in between. The receiver
# upgrades yt-dlp once a day and restarts its resolver when the version changed
# (receiver/ytdlpupdate.js) — on 2026-12-05 a process running since a month-old boot
# still had a yt-dlp YouTube had broken, so every song needing yt-dlp was skipped.
export YTCR_YTDLP_AUTO_UPDATE_HOURS=24
# Left on every interface, matching the router add-on's own UI: host networking means
# this page is then also reachable unauthenticated at <host>:8097, not just through
# ingress. Supervisor may well proxy ingress via 127.0.0.1 for a host-network add-on,
# in which case `export YTCR_ADMIN_BIND=127.0.0.1` would close that off entirely —
# worth confirming against a real instance before relying on it, because getting it
# wrong is a panel that loads nothing.

if [ ! -f "$YTCR_COOKIES" ]; then
  echo "[run] no cookie jar at $YTCR_COOKIES — resolving anonymously."
  echo "[run] Provision one with: firmware/pi-ytmusic/push_cookies.py --addon"
fi

mkdir -p /data/state
cd /data/state

# exec, so node becomes PID 1 and receives the supervisor's SIGTERM directly —
# its own handler stops the cast session and mpv cleanly. No forwarding needed.
exec node /app/index.js
