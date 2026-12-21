# YouTube Music Cast Receiver (add-on)

Plays the **YouTube Music inputs** of the
[PipeWire Audio Router](../pipewire_audio_router/README.md): each input is a device in the
YouTube Music app's cast list, and its audio goes straight into the router's own PipeWire
graph — no RTP, no second PipeWire.

```
YouTube Music app --DIAL/Lounge--> node /app/index.js (one cast target per input)
    --JSON IPC--> mpv --PipeWire socket in /share--> youtube-in-<id> (the router's node)
    --> routing matrix --> speakers
```

**Inputs are configured on the router**, like its Spotify devices: on its Sources page,
*+ YouTube Music* adds one with a name (what the app lists) and an auto-stop. This add-on
reads the router's list every few seconds and starts, renames and stops cast targets to
match, without a restart. Its own page is diagnostics, the YouTube account and repairs.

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

1. **Audio route** — whether the router answers, whether its PipeWire socket is there to
   play into, and which inputs it lists. Inputs are added on the router's Sources page
   (*+ YouTube Music*); where each one *plays* is chosen on the router's Routing page.
2. **YouTube account** — upload a `cookies.txt`; the page tells you whether it can
   authenticate *before* storing it, and *Test playback* proves it resolves a real video with
   this box's own yt-dlp. The page also spells out how to export one with yt-dlp, including
   the part that actually matters: use a browser profile you then abandon.
3. **Playback** — the auto-stop, read-only here: the most the receiver plays without a break
   before it stops by itself, default **3 hours** (`0` never stops). The song playing then
   still finishes; a pause of 10 minutes, or starting something yourself, starts the count
   again. It is set per input on the router's Sources page.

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
| `cipher_url` | *(empty)* | yt-cipher server that solves YouTube's JS challenges off-box. Empty (or `none`) solves locally, which is faster now: 15-58 ms in the resident worker against four WAN round trips. **Note:** an option with a default in `config.yaml` cannot be cleared from the UI — Supervisor re-applies the default when the key is absent — which is why this one has none |
| `pot_provider_url` | *(empty)* | A bgutil PO-token provider, only if YouTube starts demanding PO tokens |
| `bind_address` | *(auto)* | Pin the DIAL servers to one local IP; only needed on a multi-homed host, where answering SSDP on the wrong address makes senders silently drop the device |
| `audio_cache_mb` | `1024` | Played songs kept on disk (`/data/audio-cache`), so a song heard before starts from a file; least recently played go first. `0` turns it off. Not included in backups |
| `log_level` | `info` | |

Names, auto-stop and the number of cast targets are the router's (its Sources page);
ports are this add-on's own business. The former options of the RTP version are still
accepted, so a saved value does no harm; `device_name`, `rtp_port`, `dial_port` and
`control_port` are read once, for the hand-over below, and `rtp_host` and
`report_metadata` not at all.

### Inputs, and the move from RTP

Each input is one device in the YouTube Music app's cast list, under its name. Each plays
its own songs, so different phones (or Home Assistant) can play different music on
different speakers at once. What is about YouTube rather than about one cast is shared:
the resolver, the audio cache (a song cached by one input starts from the file on every
other), the cookie jar and yt-dlp updates.

- **Adding, renaming, removing:** on the router's Sources page. A new input shows up in
  the app's cast list within a few seconds. A renamed one restarts its cast target, so
  the phone sees the new name: its song stops, the phone has to cast again, and its
  auto-stop count starts over. The other inputs go on playing. An input that will not
  start is retried every 30 s and says why in the activity list.
- **How many:** at most 17, one per DIAL port in the pools below.
- **Ports:** the first input has DIAL `8098` and its control API on `127.0.0.1:8094`, the
  others DIAL 8111-8126 and control 8131-8146, kept per input in `/data/state/inputs.json`.
- **What is per input:** its Lounge screens (`/data/state/streams/<id>/lounge.json`), its
  auto-stop counter, its volume and its now-playing. The activity list shows every input,
  each line labelled with the one it is about; the buttons at the top of the page pick
  which one the page shows.
- **When the router restarts:** a song keeps going silently while the router's PipeWire
  is away, and once it is back each player restarts and goes on where the song had got
  to (`receiver/routeraudio.js`). Nothing is skipped.
- **The move from RTP, once:** on an install that ran the RTP version, the first start
  of this version hands the stream(s) it used to send over RTP to the router
  (`POST /api/youtube/adopt`): the router turns the RTP source into a YouTube Music input
  with the same id and label, and its routing links and music-group presets move along. A
  stream the router has no RTP source for (or whose port a Bluetooth bridge sends to)
  becomes a new input instead; a hand-over the router cannot take yet is tried again every
  few seconds. A fresh install starts with no input. The first stream keeps its state, so the phone still
  knows the device, and Home Assistant moves its media player to the new input — same
  entity id. Former `extra_streams` are not carried over (the Supervisor drops options the
  schema no longer has): add them again on the router.
- **Limits:** a phone casts to one device at a time, so two inputs playing at once need
  two phones, or one started from Home Assistant. Two inputs playing songs that are not
  cached mean twice the YouTube requests on one account, which makes the "confirm you're
  not a bot" check more likely.

`host_network: true` is required twice over: DIAL discovery is SSDP multicast, so the phone
can only find the receiver if it shares the host's LAN interface, and the router's API is on
the same host's loopback. `/share` is mapped read-only for the router's PipeWire socket.
`SYS_NICE` lets each player's PipeWire client raise its data thread to `SCHED_FIFO` so a
resolve cannot starve playback. The ingress panel is for setup, not playback — that is
the phone's app, or Home Assistant (below).

## Control from Home Assistant

With the [PipeWire Audio Router integration](../custom_components/pipewire_audio_router/README.md)
installed, each input appears as a media player named after it — **`media_player.youtube_music`**
for an input called *YouTube Music*: play, pause, stop, next, previous, seek, the current song with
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

Nothing to configure: each input's control API listens on loopback (`8094` for the first,
`8131`-`8146` for the others) and is announced to the router once a minute; the
integration finds it there. A phone that is casting stays in charge of its own queue and sees every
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

[`rootfs/run.sh`](rootfs/run.sh) refreshes `yt-dlp`/`yt-dlp-ejs`/`yt-dlp-remote-cipher` before
the receiver starts (the image bakes them in, but YouTube breaks extractors on its own
schedule), passes the streams of before for the one-time hand-over, and `exec`s node so it
becomes PID 1 and gets Supervisor's `SIGTERM` directly — its own handler stops the cast
sessions and the players cleanly. There is no PipeWire, WirePlumber or D-Bus of its own any
more: each player is a client of the router's PipeWire (`PIPEWIRE_REMOTE`).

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
