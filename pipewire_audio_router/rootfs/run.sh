#!/bin/bash
set -e

export XDG_RUNTIME_DIR=/run/pipewire
mkdir -p "$XDG_RUNTIME_DIR"
chmod 700 "$XDG_RUNTIME_DIR"

# Restart-idempotency: a `docker restart` (and the HA supervisor's stop/start of
# an add-on) reuses the container's writable /run, so socket files from the
# previous boot survive. The pipewire sockets are normally re-bound fine, but a
# leftover from an unclean exit would block the daemon, so drop them so a
# restart boots exactly like a fresh start.
rm -f "$XDG_RUNTIME_DIR"/pipewire-0 "$XDG_RUNTIME_DIR"/pipewire-0-manager

# PipeWire's sockets go into /share when it is mounted, so the YouTube Music add-on
# (which maps /share too) can play straight into this graph instead of sending RTP
# — see bridge-daemon/src/sources/youtube.rs. PIPEWIRE_RUNTIME_DIR moves the sockets
# only (D-Bus and the rest stay in XDG_RUNTIME_DIR); links from the usual place keep
# `docker exec … pw-top` and friends working. Without /share (a dev run) nothing
# changes, and the YouTube inputs report that they cannot play.
# Best effort: a /share that cannot hold the directory leaves the sockets where they were.
SHARED_PW_DIR=/share/pipewire-audio-router
if [ -d /share ] && [ -w /share ]; then
    [ -e "$SHARED_PW_DIR" ] && [ ! -d "$SHARED_PW_DIR" ] && rm -f "$SHARED_PW_DIR"
    if mkdir -p "$SHARED_PW_DIR" 2>/dev/null && chmod 700 "$SHARED_PW_DIR"; then
        export PIPEWIRE_RUNTIME_DIR="$SHARED_PW_DIR"
        rm -f "$PIPEWIRE_RUNTIME_DIR"/pipewire-0 "$PIPEWIRE_RUNTIME_DIR"/pipewire-0-manager
    else
        echo "[run] WARNING: cannot use $SHARED_PW_DIR — the YouTube Music add-on will not be able to play"
    fi
fi
PW_SOCKET_DIR="${PIPEWIRE_RUNTIME_DIR:-$XDG_RUNTIME_DIR}"

# Private per-container D-Bus session bus. Some PipeWire modules probe for
# a portal/rtkit and fall back gracefully when absent
# (spikes/01-headless-pipewire.md) — cheap to provide regardless.
eval "$(dbus-launch --sh-syntax)"
export DBUS_SESSION_BUS_ADDRESS

# Nothing audio-related is statically configured before pipewire starts. Outputs
# (AirPlay-2 + sendspin) are auto-discovered virtual endpoints, and the bridge
# daemon loads the RTP-source module into its own PipeWire context at runtime —
# hot-reloadable via the REST API — so there's nothing to generate up front. See
# docs/decisions.md "Loading PipeWire modules at runtime" and
# bridge-daemon/src/pw_module.rs.

pipewire &
PIDS=("$!")

for _ in $(seq 1 50); do
    [ -S "$PW_SOCKET_DIR/pipewire-0" ] && break
    sleep 0.1
done
if [ -n "${PIPEWIRE_RUNTIME_DIR:-}" ]; then
    ln -sf "$PIPEWIRE_RUNTIME_DIR/pipewire-0" "$XDG_RUNTIME_DIR/pipewire-0"
    ln -sf "$PIPEWIRE_RUNTIME_DIR/pipewire-0-manager" "$XDG_RUNTIME_DIR/pipewire-0-manager"
fi

wireplumber &
PIDS+=("$!")

sleep 1

# The bridge daemon owns everything user-configurable at runtime, all
# in-process: it runs the native AirPlay-receive source (airplay_source.rs) and
# the RTP source, drives AirPlay-2 receivers with in-process senders
# (ap2_server.rs), and hosts the embedded sendspin server per output
# (sendspin_server.rs). No source/adapter subprocesses to spawn or supervise, and
# no boot-time process plan — the AirPlay/RTP sources and all outputs are managed
# live via the API (see bridge-daemon/src/sources_store.rs and docs/decisions.md).
# mDNS discovery/advertising is all mdns-sd (no avahi/system-D-Bus daemon).
bridge-daemon serve &
DAEMON_PID="$!"
PIDS+=("$DAEMON_PID")

# Graceful stop. run.sh is PID 1, so when the supervisor sends SIGTERM we must
# forward it to the bridge daemon AND wait for the daemon to finish its own
# shutdown before letting this script exit — otherwise PID 1 exits the instant it
# forwards the signal, the container tears down, and the daemon is SIGKILLed
# mid-cleanup. The daemon's shutdown sends an AppleMIDI `BY` to every pw-sink
# receiver (so they drop the session immediately instead of stalling on a stale
# one until it times out), RTSP-TEARDOWNs every AirPlay-2 session (a receiver
# accepts only one at a time and holds an unclosed one until it times out — which
# is what makes the first connect after a restart fail; bounded to ~3s per group),
# unregisters its mDNS adverts, and stops the AirPlay source. The wait is bounded
# so a wedged daemon can't block the stop forever (the supervisor's own stop
# timeout, ~10s, is the outer bound regardless).
shutdown() {
    kill -TERM "$DAEMON_PID" 2>/dev/null || true
    for _ in $(seq 1 80); do            # up to ~8s for a clean daemon exit
        kill -0 "$DAEMON_PID" 2>/dev/null || break
        sleep 0.1
    done
    kill "${PIDS[@]}" 2>/dev/null || true   # then stop pipewire + wireplumber
    exit 0
}
trap shutdown TERM INT

# Fail-fast: if any component dies unexpectedly, exit so the add-on
# supervisor (Docker/HA) restarts the whole container rather than limping
# along with a dead component.
wait -n "${PIDS[@]}"
