# YouTube Music Cast Receiver (add-on)

Makes the **Cast button in the YouTube Music app** target the
[PipeWire Audio Router](../pipewire_audio_router/README.md), by running a DIAL + Lounge
receiver next to it and feeding its audio in as an RTP source.

```
YouTube Music app --DIAL/Lounge--> node /app/index.js
    --JSON IPC--> mpv --> ytm-out (module-rtp-sink)
    --UDP/RTP:46002--> audio router --> routing matrix --> speakers
```

**Installable in one click from this repository's store — and deliberately no further than
that.** It depends on unofficial protocols and on `yt-dlp` keeping pace with YouTube, it plays
from the owner's own signed-in account, and distributing it more widely would be against
YouTube's ToS, so it is not submitted to any community store. How it works, why it is shaped
this way, and every measured gotcha behind it:
[`docs/ytmusic-receiver.md`](../docs/ytmusic-receiver.md).

The receiver application is **shared** with the Raspberry Pi deployment and lives at
[`firmware/pi-ytmusic/receiver/`](../firmware/pi-ytmusic/README.md), which stays canonical —
that role is installed by `scp -r firmware/pi-ytmusic`, so it has to be self-contained.
`scripts/deploy-dev.sh ytmusic` stages a copy into `./receiver/` (gitignored) before
building, because Docker cannot `COPY` from outside its build context.

## Install

Install it from the add-on store, start it, and open its panel. Everything else is on that
page:

1. **Audio route** — one button creates the RTP source this receiver sends to on the
   [audio router](../pipewire_audio_router/README.md) (`port 46002`, `rate 48000`,
   `ignore_ssrc true`), or corrects those settings on a source that already exists. Without
   it the audio has nowhere to go and metadata reports come back `404`. Where it *plays* is
   still yours to choose, in the router's own Routing page.
2. **YouTube account** — upload a `cookies.txt`; the page tells you whether it can
   authenticate *before* storing it, and *Test playback* proves it resolves a real video with
   this box's own yt-dlp. The page also spells out how to export one with yt-dlp, including
   the part that actually matters: use a browser profile you then abandon.
3. **Playback** — the auto-stop: the most the receiver plays without a break before it stops
   by itself, default **3 hours** (`0` never stops). The song playing then still finishes; a
   pause of 10 minutes, or starting something yourself, starts the count again.

With no jar the receiver resolves anonymously — no Premium, no ad-free playback, and YouTube
stops answering before long. The jar is a live, rotating credential rather than a config
file; the reasoning is in
[`docs/ytmusic-receiver.md`](../docs/ytmusic-receiver.md#cookies), and the page enforces it
(it refuses an export older than the jar already on disk unless you insist).

The image is **prebuilt and pulled**, never assembled on the device: there is no compiler
involved, but `apt` + `npm install` + a pip venv under emulation on a Pi 4 is the slow part.
`.github/workflows/build-addon.yml` publishes it for `amd64`/`aarch64`, and `image:` in
`config.yaml` is what makes Supervisor pull it.

To push an uncommitted build from the workstation:

```bash
./scripts/deploy-dev.sh ytmusic
```

From a workstation with Firefox, `firmware/pi-ytmusic/cookie_setup.py` does the whole login
in one run: it installs a current yt-dlp, opens a dedicated Firefox profile for you to sign in
when the add-on's login is missing or dead, exports the cookies, pushes them and checks them in
the add-on. It prints every step that needs you as "Next step", and a rerun continues where the
last one stopped. `firmware/pi-ytmusic/push_cookies.py --addon` is the lower-level tool it uses;
the page and both tools judge a jar with the same code (`receiver/cookie_jar.py`), so they
cannot disagree about what a valid jar is.

## Options

| Option | Default | What |
|---|---|---|
| `device_name` | `Musik (Home Assistant)` | Name shown in the app's Cast menu |
| `rtp_host` / `rtp_port` | `127.0.0.1` / `46002` | Where the audio is sent. Loopback when the router runs on this host. Not 46000/46001 — those belong to the Bluetooth bridge and the Pi receiver |
| `dial_port` | `8098` | DIAL/SSDP HTTP port. Not 8099 — that is the audio router's |
| `cipher_url` | *(empty)* | yt-cipher server that solves YouTube's JS challenges off-box. Empty (or `none`) solves locally, which is faster now: 15-58 ms in the resident worker against four WAN round trips. **Note:** an option with a default in `config.yaml` cannot be cleared from the UI — Supervisor re-applies the default when the key is absent — which is why this one has none |
| `bind_address` | *(auto)* | Pin the DIAL server to one local IP; only needed on a multi-homed host, where answering SSDP on the wrong address makes senders silently drop the device |
| `report_metadata` | `true` | Report now-playing (title/artist/album/artwork/position) to the router's API |
| `control_port` | `8094` | The control API Home Assistant drives playback through — on `127.0.0.1` only, see below. Not 8096 (Jellyfin) or 8095 (Music Assistant) |
| `audio_cache_mb` | `1024` | Played songs kept on disk (`/data/audio-cache`), so a song heard before starts from a file; least recently played go first. `0` turns it off. Not included in backups |
| `log_level` | `info` | |
| `extra_streams` | *(none)* | More cast targets, each `{name, rtp_port}` (the port is optional). Easiest edited on the admin page; see below |

### Several streams

Each `extra_streams` entry is one more device in the YouTube Music app's cast list, under
its `name`, and one more RTP source on the router. Each plays its own songs, so different
phones (or Home Assistant) can play different music on different speakers at once; route
each source wherever it should play, as with the first one. What is about YouTube rather
than about one cast is shared: the resolver, the audio cache (a song cached by one stream
starts from the file on every other), the cookie jar and yt-dlp updates.

**On the admin page** (the add-on's sidebar panel), the Streams section lists them: add
one, rename it, give it a port or leave the port empty, remove it, then **Save and
restart**. The list is stored in the add-on's options, so the Configuration tab shows the
same thing and can edit it too:

```yaml
extra_streams:
  - name: Küche
  - name: Bad
    rtp_port: 46010
```

Applying a change restarts the add-on, which stops whatever plays: each stream's PipeWire
sink is created when the add-on starts.

- **Ports:** an entry without `rtp_port` gets the next free one above every stream's
  (46003, 46004 …). Its DIAL server listens on 8111-8118 and its control API on
  127.0.0.1:8131-8138, by position in the list. At most 8 extras.
- **The router source:** created by the add-on when an extra stream starts, labelled with
  the stream's name, and removed when the stream is removed on the admin page. Home
  Assistant gets a media player for it like the first one's. The buttons at the top of
  the admin page pick which stream the page shows.
- **What is per stream:** its Lounge screens (`/data/state/streams/<id>/lounge.json`), its
  auto-stop, its volume and its now-playing. The activity list shows every stream, each
  line labelled with the stream it is about.
- **Limits:** a phone casts to one device at a time, so two streams playing at once need
  two phones, or one started from Home Assistant. Two streams playing songs that are not
  cached mean twice the YouTube requests on one account, which makes the "confirm you're
  not a bot" check more likely.
- **Clashes:** a name already used, or an RTP port already taken, skips the entry (the log
  says so). The first stream keeps its state and pairing where it always was.

`host_network: true` is required twice over: DIAL discovery is SSDP multicast, so the phone
can only find the receiver if it shares the host's LAN interface, and the RTP target is the
router add-on on the same host. `SYS_NICE` lets PipeWire raise its data loop to `SCHED_FIFO`
so a resolve cannot starve playback. The ingress panel is for setup, not playback — that is
the phone's app, or Home Assistant (below).

## Control from Home Assistant

With the [PipeWire Audio Router integration](../custom_components/pipewire_audio_router/README.md)
installed, this receiver appears as **`media_player.youtube_music`** (named after its RTP
source on the router): play, pause, stop, next, previous, seek, the current song with
artist, album and art, the next entries of the queue, and a media browser with the
queue, the lists **recently played here**, and the account's library and history.
`play_media` starts any of those **without a phone**:

```yaml
action: media_player.play_media
target:
  entity_id: media_player.youtube_music
data:
  media_content_id: ytmusic:playlist:LM      # Liked Music; or any id from the browser
  media_content_type: playlist
```

Nothing to configure: the receiver serves its control API on `127.0.0.1:8094` and
announces it to the router once a minute; the integration finds it there. The router
needs this receiver's RTP source (the panel's first button) before it accepts the
announcement. A phone that is casting stays in charge of its own queue and sees every
pause or skip made from Home Assistant; starting something from Home Assistant takes over
from it, the way a second phone casting would. Without a cookie jar, *recently played*
still works and public playlists still start; the library and history need the jar.

The entity's full contract — states, attributes, media ids, the browse tree — is in the
[integration's README](../custom_components/pipewire_audio_router/README.md#controllable-sources-media_player);
how it works and what it cannot do, in
[docs/ytmusic-receiver.md](../docs/ytmusic-receiver.md#control-from-home-assistant).

```bash
# what Home Assistant sees, from the HA host
curl -s 127.0.0.1:8094/api/state | python3 -m json.tool
curl -s '127.0.0.1:8094/api/browse?id=ytmusic:recent&lang=de'
curl -s 127.0.0.1:8099/api/sources | python3 -c 'import json,sys; [print(s["label"], s.get("control")) for s in json.load(sys.stdin)["sources"]]'
```

## What runs inside

[`rootfs/run.sh`](rootfs/run.sh) generates the `ytm-out` RTP sink from the options (a static
drop-in cannot know the configured host/port), starts a private D-Bus + `pipewire` +
`wireplumber`, refreshes `yt-dlp`/`yt-dlp-ejs`/`yt-dlp-remote-cipher` in the background (the
image bakes them in, but YouTube breaks extractors on its own schedule), and `exec`s node so
it becomes PID 1 and gets Supervisor's `SIGTERM` directly — its own handler stops the cast
session and mpv cleanly.

The JS runtime here is **node 22** (Ubuntu 26.04's), which yt-dlp accepts and which is ~4×
faster at the `n` challenge than quickjs; quickjs is installed as a fallback only, and is
what the armv7 Pi has to use.

Resolution goes through **one long-lived yt-dlp** ([`ytdlp_daemon.py`](../firmware/pi-ytmusic/receiver/ytdlp_daemon.py),
spawned by `ytdlp.js` on `/opt/ytdlp/bin/python3`) rather than a process per track, because
everything expensive about a resolve — the Python start, the player JS, the PO token — is
process-local state in yt-dlp. It resolves one throwaway video at startup to warm those
caches, and falls back to spawning `yt-dlp` per track if it cannot start. The startup line
says which: `resolver: long-lived yt-dlp` or `resolver: yt-dlp per track`.

YouTube's `n` challenge is solved in **a resident `node`** that keeps the solver closures per
player version ([`jsc_resident.py`](../firmware/pi-ytmusic/receiver/jsc_resident.py)), because
that challenge was the whole cost of an authenticated resolve: 15 s on this hardware, of which
~12 s was re-parsing the 2.8 MB player JS on every track and ~0 ms was the actual solving.
Steady state is now single-digit milliseconds — `jsc: solved 2 challenge(s) … [memory]` in the
log. If the worker cannot start, yt-dlp's own `node` provider takes over, and it reads the
same cached preprocessed player from `/data/yt-dlp-cache`.

The cookie jar, the DIAL identity and yt-dlp's own cache (`/data/yt-dlp-cache`) live in
`/data`, so the phone keeps recognising the same device across restarts and a restart does
not re-fetch the challenge-solver scripts.

## When a track will not play

A resolved URL that answers `403` is caught before mpv sees it (`#verify`), and the receiver
then works down a ladder: the same video through `web_safari`, then `mweb`, then a resolver
restart, then mpv's own resolution. Ad enforcement is reported per client, and every URL ever
rejected here belonged to an ad-carrying video, so a different client is the cheapest thing
to try.

If all of that fails, a **diagnostic report** lands in `/data/403-diagnostics/` — the video
swept across ten `player_client` values with the HTTP status of each resulting URL, plus ad
markers. That is the artefact to look at (or hand over) after a bad track: these rejections
come in windows and cannot be reconstructed once the window closes.

```bash
ha addons logs local_ytmusic_receiver | grep -E '403|diagnos'
```

## Logs

```bash
ha addons logs local_ytmusic_receiver
```

A connect logs `sender connected: … — YouTube Music`, each track logs `play <videoId>`, and
mpv's own failures (i.e. `yt-dlp` breakage — the most likely cause of "casting connects but
nothing plays") surface there too.
