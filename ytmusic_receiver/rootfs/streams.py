"""The streams this add-on ran before its inputs moved to the audio router (run.sh).

Only read once now: the receiver hands these over to the router the first time it runs
without an inputs.json (receiver/routerinputs.js `handOver`) — the router keeps each RTP
source's id, label and routing as a YouTube Music input. The first stream comes from the
top-level options (device_name, rtp_port, dial_port, control_port); `extra_streams`
entries, where an older options.json still has them, add one more each.

    streams.py json NAME RTP_PORT DIAL_PORT CONTROL_PORT   the list, as JSON (YTCR_LEGACY_STREAMS)
    streams.py sinks JSON       "sink<TAB>rtp port<TAB>name" per stream
    streams.py describe JSON    one log line per stream
"""

import json
import os
import re
import sys
import unicodedata

OPTIONS = os.environ.get("STREAMS_OPTIONS", "/data/options.json")
#: Extra streams at most. Each costs an mpv, a DIAL server and two Lounge sessions.
MAX_EXTRA = 8
#: The extras' ports: 8111-8118 (DIAL) and 8131-8138 (control), clear of the first
#: stream's (8094, 8098), the admin page (8097), the router's API (8099) and Home
#: Assistant (8123).
DIAL_BASE = 8110
CONTROL_BASE = 8130


def slug(text):
    """The id receiver/streams.js derives from a name (`streamId`)."""
    text = unicodedata.normalize("NFKD", text).encode("ascii", "ignore").decode().lower()
    return re.sub(r"[^a-z0-9]+", "-", text).strip("-") or "stream"


def build(name, rtp, dial, control, extra):
    streams = [{"name": name, "sink": "ytm-out", "rtpPort": rtp, "dialPort": dial, "controlPort": control}]
    # The first stream's id is "main" (receiver/streams.js); a clash with it or between
    # two names gets a number, and an RTP port already taken skips the entry, because
    # the receiver refuses to start with two streams on one port.
    ids, ports, names = {"main"}, {rtp}, {name.lower()}
    for i, entry in enumerate(extra[:MAX_EXTRA], start=1):
        sname = str((entry or {}).get("name") or "").strip()
        if not sname:
            print(f"[run] extra_streams entry {i} has no name — skipped", file=sys.stderr)
            continue
        if sname.lower() in names:
            print(f'[run] extra_streams entry {i}: the name "{sname}" is taken — skipped', file=sys.stderr)
            continue
        base = sid = slug(sname)
        n = 2
        while sid in ids:
            sid, n = f"{base}-{n}", n + 1
        # Without a port: the first free one above every port in use.
        port = int(entry.get("rtp_port") or 0) or max(ports) + 1
        if port in ports:
            print(f'[run] extra_streams entry {i} ("{sname}"): RTP port {port} is taken — skipped', file=sys.stderr)
            continue
        ids.add(sid)
        ports.add(port)
        names.add(sname.lower())
        streams.append({"id": sid, "name": sname, "sink": f"ytm-out-{sid}", "rtpPort": port,
                        "dialPort": DIAL_BASE + i, "controlPort": CONTROL_BASE + i})
    if len(extra) > MAX_EXTRA:
        print(f"[run] {len(extra) - MAX_EXTRA} extra_streams beyond the first {MAX_EXTRA} skipped",
              file=sys.stderr)
    return streams


def extra_streams(path=OPTIONS):
    try:
        with open(path) as f:
            return json.load(f).get("extra_streams") or []
    except (OSError, ValueError):
        return []


def main(argv):
    cmd = argv[1]
    if cmd == "json":
        name, rtp, dial, control = argv[2], int(argv[3]), int(argv[4]), int(argv[5])
        print(json.dumps(build(name, rtp, dial, control, extra_streams())))
    elif cmd == "sinks":
        for s in json.loads(argv[2]):
            print(s["sink"], s["rtpPort"], s["name"], sep="\t")
    elif cmd == "describe":
        for s in json.loads(argv[2]):
            print(f'[run] stream "{s["name"]}": DIAL :{s["dialPort"]}, sink {s["sink"]} '
                  f'-> RTP :{s["rtpPort"]}, control :{s["controlPort"]}')
    else:
        raise SystemExit(f"unknown command {cmd!r}")


if __name__ == "__main__":
    main(sys.argv)
