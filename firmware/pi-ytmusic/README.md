# YouTube Music cast receiver → RTP (Pi role)

Makes the **Cast button in the YouTube Music phone app** target the house audio system, by
running a DIAL + Lounge receiver on the same Raspberry Pi as the
[Bluetooth → RTP bridge](../pi-bridge/README.md) and feeding its audio into the
[PipeWire audio router add-on](../../pipewire_audio_router/README.md) as a second RTP
source.

```
YouTube Music app --DIAL/Lounge--> receiver/ (Node)
    --JSON IPC--> mpv --> ytm-out (module-rtp-sink)
    --UDP/RTP:46001--> add-on --> routing matrix --> speakers
```

**Personal install, not a published feature.** It depends on unofficial protocols and on
`yt-dlp` keeping pace with YouTube, so it needs ongoing maintenance and is against
YouTube's ToS to distribute. Full rationale, measurements and hard-won gotchas:
[`docs/ytmusic-receiver.md`](../../docs/ytmusic-receiver.md).

Google Cast itself is **not** used — a Cast receiver needs a Google-signed device
certificate. DIAL + the Lounge API is YouTube's surviving pre-Cast path and needs no such
thing.

The same `receiver/` app also runs as a local Home Assistant add-on
([`ytmusic_receiver/`](../../ytmusic_receiver/README.md), RTP port 46002, DIAL port 8098).
The two coexist: the add-on resolves faster on a Pi 4's cores, this one keeps working
across HA restarts and updates. This directory stays canonical, because the Pi role is
installed by copying it wholesale.

## Install

Copy the **whole directory** (the setup script installs `receiver/` from next to itself):

```bash
scp -r firmware/pi-ytmusic david@turnerstr-bluetooth.local:~/
ssh david@turnerstr-bluetooth.local \
  '~/pi-ytmusic/setup_pi_ytmusic.py --host 192.168.178.22 --name "Turnerstr Musik"'
```

- `--host` (required): the add-on / HA host the RTP is sent to.
- `--name`: the name shown in the app's Cast menu.
- `--port` (default `46001`): must match the add-on's RTP source for this role.
- `--bind-address`: pin the DIAL server to one local IP. Needed on a multi-homed host —
  answering SSDP on the wrong address makes senders silently drop the device.
- `--cipher-url`: the yt-cipher server that solves YouTube's JS challenges off-box (~3×
  faster than this hardware manages locally; the local runtime stays as the automatic
  fallback). `none` solves only locally.
- `--control-port`: serve the receiver's control API on this port, so Home Assistant can
  play, pause, skip and start playlists on this Pi without a phone
  (`media_player.<source label>`, see
  [docs/ytmusic-receiver.md](../../docs/ytmusic-receiver.md#control-from-home-assistant)).
  **Off by default**: here it has to listen on the LAN, unauthenticated. It writes no
  credential, but turn it on only for a network you trust.
- `--no-service`: set up the audio path only (no cast receiver).
- `--test-tone`: play a 440 Hz tone into the sink. **Read the warning below first.**
- `--disable`: remove this role (leaves the Bluetooth bridge alone).

Idempotent — safe to re-run. Run it **as the appliance user**, not root.

The script also drops in `LimitRTPRIO=95` on `user@<uid>.service`, without which PipeWire's
data loops run `SCHED_OTHER` here and a resolve spike is enough to stutter playback (the
distro's `@pipewire` limits.d route does nothing on this box — `user@.service` never passes
through `pam_limits`). That limit is only inherited when the user manager starts, so it
needs a **reboot** to take effect; the verification asserts the live scheduling class.

On the add-on, add an RTP source with `port 46001`, `rate 48000`, `source_addr 0.0.0.0`,
and route it wherever you want the music.

## Cookies (for Premium / ad-free, and increasingly to resolve at all)

The jar is a **live, rotating credential**: `yt-dlp --cookies FILE` reads from *and writes
back to* FILE. For the **Home Assistant add-on**, run the guide from a workstation with Firefox:

```bash
./cookie_setup.py              # does what is missing; "Next step: ..." when it needs you
```

It keeps a current yt-dlp in `~/.local/share/ytdlp-venv`, and does nothing while the add-on's
login still works. Otherwise it opens a dedicated Firefox profile `ytm` at music.youtube.com,
waits for you to sign in and close the window, then exports, pushes and checks the cookies.
Don't open that profile otherwise (the next paragraphs say why). For the Pi, or another
browser, use the tool underneath directly:

```bash
./push_cookies.py --from-browser firefox:ytm     # extract, filter, push, verify
./push_cookies.py --file ~/cookies.txt --inspect # what's in it + expiry, no push
./push_cookies.py --check                        # is the jar on the Pi still good?
```

This is the path *here*. The shared receiver app also carries a web page that can take an
upload (`receiver/admin.js`, which is how the Home Assistant add-on is set up), but on the Pi
it stays **off unless you pass `--admin-port`** to `setup_pi_ytmusic.py`: in the add-on that
page sits behind Home Assistant's ingress, which authenticates the visitor, whereas here it
would be an unauthenticated LAN endpoint that writes a Google credential. Only turn it on for
a network you trust — `push_cookies.py` needs no open port at all.

**Export from a dedicated or private browser session, then close it without logging out and
never use that session again.** If the same login stays live in your everyday browser *and*
on the Pi, the two rotate against each other and Google invalidates both — usually within
hours. This single rule is the difference between a jar that lasts months and one that dies
tomorrow.

The tool only ships Google/YouTube cookies (a browser jar otherwise contains every site you
have visited), installs mode `0600`, never prints cookie values, and refuses to overwrite a
newer jar without `--force` — re-pushing an old export over a rotated one can invalidate the
session. No restart is needed: cookies are read per track.

If your workstation's yt-dlp lacks the `yt-dlp-ejs` solver scripts (most distro packages
do), resolution fails on YouTube's JS challenge — *not* on your cookies. The tool therefore
passes `--remote-components ejs:github` by default, which fetches the script at runtime and
needs nothing installed. It must be **`ejs:github`**: `ejs:npm` is a valid option value but
yt-dlp downloads the challenge solver only from GitHub, and with `ejs:npm` it skips the
download and then finds no formats — a symptom indistinguishable from having no JS runtime.
Use `--ytdlp <venv>/bin/yt-dlp --remote-components none` if you would rather install the
package than fetch at runtime.

**A stale workstation yt-dlp** fails differently once the jar is signed in: YouTube answers
the probe with *"The page needs to be reloaded"*. Ubuntu's packaged yt-dlp was 2026.03.17 in
December 2026 and failed this way; 2026.12.12 from a venv resolved with the same cookies. The
tool reports a yt-dlp older than 60 days as the likely cause and prints the venv commands.

**A running Firefox** keeps recent cookie changes, a fresh login among them, in
`cookies.sqlite-wal` until it checkpoints, and yt-dlp copies only `cookies.sqlite`. An export
taken right after signing in therefore looked signed out. The tool copies both files to a
private temp folder and merges them there before yt-dlp reads them. It also finds profiles of
the snap Firefox (`~/snap/firefox/common/.mozilla/firefox`, Ubuntu's default) and the flatpak.

`yt-dlp` on the Pi comes from pip in `~/.local/share/pi-ytmusic-venv` — never apt (Debian's
is over a year stale) — together with **`yt-dlp-ejs`** and **`yt-dlp-remote-cipher`**, and
updates weekly via `ytmusic-ytdlp-update.timer`. The solver scripts are not optional:
YouTube makes authenticated requests solve an `n` signature challenge, which needs them
**and** a JS runtime. yt-dlp enables only `deno` by default, and on armv7l the choice is
narrow: deno and bun have no 32-bit ARM builds, and Raspbian's node 20 is rejected as
`(unsupported)`. So the script installs a **private Node 22 tarball**
(`~/.local/opt/node22`) and passes `node:<path>` via `YTCR_JS_RUNTIME`; Debian's **quickjs**
(`/usr/bin/qjs`) works too and is the automatic fallback, but it has no JIT — measured, an
authenticated resolve is ~22 s with node 22 against ~90 s with quickjs. Faster still is not
solving locally at all: `--cipher-url` hands the challenge to a yt-cipher server (~7-10 s),
with the local runtime as fallback.

Whichever solver is used, yt-dlp itself is **kept alive** rather than spawned per track
(`receiver/ytdlp_daemon.py`, on the venv's own `python3`): the Python start, the player JS and
the PO token are all process-local, and paying for them once a session instead of once a track
took an anonymous Zero 2 W resolve from 6.3-7.3 s to 2.6-4.1 s. The per-track spawn remains
the fallback, so a venv whose Python cannot `import yt_dlp` still plays — just slowly, which
is why `setup_pi_ytmusic.py` reports `long-lived resolver usable: YES/NO`.

The `n` challenge itself is solved in a **resident node** (`receiver/jsc_resident.py` +
`jsc_worker.js`, on the private node 22) that keeps the solver closures per player version.
Measured on this box: **17.9 s** the first time a player version is seen, **3.7 s** on a fresh
worker whose disk cache already has it, and **4-48 ms** thereafter — against 17.9 s *every
track* before. Which of the three a solve paid is in the log: `jsc: solved 1 challenge(s) for
854a788e-main in 7ms [memory]`. With that, `--cipher-url` (a ~7-10 s network round trip) has
nothing left to buy: pass `--cipher-url none` once the log shows `[memory]` solves.

Only **authenticated** requests hit that challenge, so an anonymous test proves nothing about
it — the verification deliberately probes with the cookie jar when one is present and says so
in its output. Missing any of that looks like
"casting connects, nothing plays" — `setup_pi_ytmusic.py` therefore *resolves a video* as
part of its verification rather than just printing a version:

```bash
systemctl --user start ytmusic-ytdlp-update.service   # update now
~/.local/share/pi-ytmusic-venv/bin/yt-dlp --version
```

## Verifying

The setup script's own output checks the sink, cross-talk, the service and the DIAL
surface. Everything below is silent — no audio needed:

```bash
# on the Pi (XDG_RUNTIME_DIR is required for PipeWire CLI tools over SSH)
export XDG_RUNTIME_DIR=/run/user/$(id -u)
pw-cli ls Node | grep -E 'ytm-out|rtp-bridge'
pw-link -il | grep -A2 bt-bridge-capture     # must be rtp-bridge:monitor_*, NOT ytm-out

# the receiver's log (plain `journalctl --user` does not work here — the appliance
# user is not in the systemd-journal group)
sudo journalctl _SYSTEMD_USER_UNIT=ytmusic-receiver.service -f

# from any other host: the DIAL advert should be ONE answer with the Pi's LAN LOCATION
curl -s http://192.168.178.78:8099/ytcr/ssdp/device-desc.xml
```

⚠️ **`--test-tone` can be audible in the house.** The Bluetooth source is routed to real
speakers, and a monitor-routing mistake sends this role's audio there too. The scripted
cross-talk check exists so you can verify that *silently*; check `/api/routing` on the
add-on before making sound.

## Layout

| Path | What |
|---|---|
| `setup_pi_ytmusic.py` | The whole configurator: packages, PipeWire drop-in, app install, systemd units, verification |
| `cookie_setup.py` | Runs on a **workstation**: the guided add-on login (current yt-dlp, dedicated Firefox profile, sign-in, export, push, check) |
| `push_cookies.py` | Runs on a **workstation**: extract/filter/push the cookie jar and prove it resolves on the Pi |
| `receiver/index.js` | Entry point: env config, DIAL bind-address choice, receiver wiring |
| `receiver/player.js` | `Player` implementation mapping cast commands to mpv |
| `receiver/mpv.js` | mpv JSON-IPC client (one long-lived `mpv --idle`) |
| `receiver/resolver.js` | Pre-resolves the next track to a direct URL (30.7 s → 0.5 s per track change) |
| `receiver/metadata.js` | Reports the playing track to the add-on (title from mpv, artwork from the video id) |
| `receiver/admin.js` + `admin.html` | Status/setup page: the router's RTP source and cookie-jar upload. Off here unless `--admin-port` |
| `receiver/cookie_jar.py` | The jar rules (what authenticates, when it expires), shared with `push_cookies.py` |
| `receiver/singleton.js` | Single-instance lock, so a second mpv can never join `ytm-out` and mix into the stream |

Installed on the Pi to `~/.local/share/pi-ytmusic-receiver` with state (including the DIAL
identity) in `~/.local/state/pi-ytmusic-receiver`.

## Two things not to "tidy up"

- **`priority.session` on `ytm-out` must stay negative.** The Bluetooth role's loopback
  capture follows the *default source*, and `rtp-bridge` leaves `priority.session` unset
  (= 0) — so any positive value makes this sink's monitor win, and YouTube Music is then
  also forwarded into `bt-bridge-rtp`, out of every speaker that source feeds.
- **Never hot-restart PipeWire while a phone is connected** over Bluetooth: it orphans the
  A2DP transport until a reboot. The script refuses to; `--force-restart` overrides.
