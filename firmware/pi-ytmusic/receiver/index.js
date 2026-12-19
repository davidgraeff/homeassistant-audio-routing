/**
 * YouTube Music cast receiver.
 *
 * Ties together:
 *   - `yt-cast-receiver` — DIAL discovery + the Lounge API, i.e. how the phone
 *     finds us and drives us. No Google Cast, no device certificates (a Cast
 *     receiver would need a Google-signed device certificate; DIAL + Lounge is
 *     YouTube's surviving pre-Cast path — see ../../../docs/ytmusic-receiver.md).
 *   - `MpvPlayer` (player.js) over `MpvClient` (mpv.js) — the actual playback,
 *     into the `ytm-out` PipeWire sink (`module-rtp-sink`), which transmits to
 *     the audio-router add-on over RTP.
 *   - The control API (control.js) — play/pause/skip, start a playlist and browse
 *     without a phone, for Home Assistant — over the catalogue (catalogue.js), which
 *     asks YouTube Music what a list plays and what an id is called.
 *
 * Everything is configured by environment variable so the systemd unit (on the
 * Pi) or the add-on's run.sh is the single place that describes an install.
 * Defaults suit the Pi.
 */

import os from 'os';
import { existsSync } from 'fs';
import YouTubeCastReceiver, { Constants, Sender } from 'yt-cast-receiver';
import path from 'path';
import startAdmin from './admin.js';
import Catalogue from './catalogue.js';
import startControl, { Controller } from './control.js';
import PlayHistory from './history.js';
import MetadataReporter from './metadata.js';
import MpvClient from './mpv.js';
import MpvPlayer from './player.js';
import AudioCache from './audiocache.js';
import PlayLimit from './playlimit.js';
import CastQueueHandler from './castqueue.js';
import Resolver from './resolver.js';
import VisionOsResolver from './visionos.js';
import YtdlpDaemon from './ytdlp.js';
import YtdlpUpdater from './ytdlpupdate.js';
import Activity, { SOURCES } from './activity.js';
import { routeMusicLaunches } from './dialtheme.js';
import { overrideScreenIdentity } from './screenidentity.js';
import { acknowledgeHonestly } from './loungeack.js';
import { sendScreenSecrets } from './screensecret.js';
import { AlreadyRunningError } from './singleton.js';

/** Interfaces that must never be advertised over DIAL. */
const IGNORED_IFACE = /^(lo|docker|veth|br-|virbr|tailscale|zt|wg)/;

/**
 * Pick the LAN address to bind the DIAL server to.
 *
 * This is not cosmetic. An SSDP responder left to its own devices on a
 * multi-homed host answers on *every* interface with the same USN, and a sender
 * that keeps the wrong answer cannot fetch our device description and silently
 * drops us, with nothing logged on our side — measured on a box with a `docker0`,
 * which answered every M-SEARCH twice. Bind explicitly, and log what was chosen.
 */
function pickBindAddress(logger) {
  if (process.env.YTCR_BIND_ADDRESS) {
    return process.env.YTCR_BIND_ADDRESS;
  }
  const candidates = [];
  for (const [ name, addrs ] of Object.entries(os.networkInterfaces())) {
    if (IGNORED_IFACE.test(name)) {
      continue;
    }
    for (const a of addrs ?? []) {
      if (a.family === 'IPv4' && !a.internal) {
        candidates.push({ name, address: a.address });
      }
    }
  }
  if (candidates.length === 0) {
    logger.warn('[ytcr] no usable LAN interface found — letting the DIAL server bind everything');
    return undefined;
  }
  if (candidates.length > 1) {
    logger.warn(
      `[ytcr] multiple LAN interfaces (${candidates.map((c) => `${c.name}=${c.address}`).join(', ')}); ` +
      `using ${candidates[0].address}. Set YTCR_BIND_ADDRESS to override.`);
  }
  return candidates[0].address;
}

function buildMpvArgs() {
  const audioDevice = process.env.YTCR_AUDIO_DEVICE || 'pipewire/ytm-out';
  const args = [
    '--idle=yes',
    '--no-video',
    // NOT `--no-terminal`: that disables mpv's messages entirely, so yt-dlp /
    // ytdl_hook failures vanish and mpv.js's stderr forwarding receives nothing —
    // a resolution failure then looks identical to a hang. Keep messages, drop only
    // terminal *input* handling (there is no tty under systemd anyway).
    '--input-terminal=no',
    '--msg-level=all=warn',
    // Pin the output to the `ytm-out` RTP sink. Without this WirePlumber picks a
    // device, and on this box the wrong pick means the audio never leaves the Pi.
    `--audio-device=${audioDevice}`,
    // Keep the device open across playlist items so the RTP sink is not torn
    // down between songs. Deliberately NOT an option that streams silence
    // forever: `ytm-out` transmits whenever it has a client, so that would put
    // ~1.5 Mbit/s of silence on the radio around the clock.
    '--gapless-audio=yes',
    // Prefer the native 48 kHz Opus stream: `ytm-out` is 48 kHz and so is the
    // router graph, so this keeps the whole path resample-free.
    '--ytdl-format=bestaudio/best',
    '--volume=100',
    // Output-buffer slack, up from mpv's 0.2 s default. This is the knob that
    // absorbs a *scheduling* hiccup: on this box a resolve spike (or anything else
    // that briefly preempts mpv) has under 200 ms to be serviced before the sink
    // runs dry, and a dry sink is an audible gap. One second costs one second of
    // added latency, which this design already accepts — the phone's progress bar
    // leading the sound is documented as expected.
    '--audio-buffer=1',
    // Say it rather than rely on `auto` classifying a bare googlevideo URL as a
    // network stream — with `resolver.js` prefetching, that is what mpv is handed.
    '--cache=yes',
    // Bound the demuxer cache. NOT a readahead limit: `--cache-secs` defaults to
    // 3600000 and overrides `--demuxer-readahead-secs` whenever the cache is on, so
    // mpv reads as far ahead as the network allows either way — this only caps how
    // much RAM that may occupy. mpv's own default is 150 MiB, which on a 512 MB box
    // that is already swapping (measured: 708k pages out) would let one long track
    // push the player into swap. 32 MiB is ~30 min of Opus, so it never binds in
    // practice.
    '--demuxer-max-bytes=32MiB',
    // Retry a 5xx instead of failing the file. googlevideo answers the open-ended GET mpv
    // streams with intermittently with 503 — 3 of 8 opens of URLs that had just passed
    // resolver.js's two-byte check, measured on the add-on — and ffmpeg's HTTP client
    // gives up on the first one unless told otherwise. With these, 9 of 10 opened; the
    // rest is player.js's retry, which falls back to the audio cache's copy.
    '--stream-lavf-o=reconnect=1,reconnect_streamed=1,reconnect_on_http_error=5xx,reconnect_delay_max=2',
  ];
  if (process.env.YTCR_YTDL_PATH) {
    args.push(`--script-opts=ytdl_hook-ytdl_path=${process.env.YTCR_YTDL_PATH}`);
  }

  // Options forwarded to yt-dlp itself. Each goes through
  // `--ytdl-raw-options-append` rather than `--ytdl-raw-options=`, because the
  // latter REPLACES the whole key/value list — a second occurrence would silently
  // drop the first.
  const rawOptions = [];

  // YouTube makes *authenticated* requests solve an `n` signature challenge,
  // which yt-dlp can only do with an external JavaScript runtime. Without one it
  // finds NO formats at all and every track fails — while anonymous playback keeps
  // working, which makes this easy to misdiagnose.
  //
  // yt-dlp enables only `deno` by default, and on this Pi (armv7l) none of the
  // obvious choices work: deno and bun have no 32-bit ARM builds, and Raspbian's
  // node 20 is reported `(unsupported)` by yt-dlp's provider. Debian's `quickjs`
  // does — verified with cookies on the hardware — but it has no JIT, so the setup
  // script installs a private Node 22 and the unit passes `node:<path>` (~22 s vs
  // ~90 s per authenticated resolve). The add-on passes plain `node`. `quickjs` is
  // the fallback, and hence this default.
  rawOptions.push(`js-runtimes=${process.env.YTCR_JS_RUNTIME || 'quickjs'}`);

  // Same persistent yt-dlp cache the resolver uses (resolver.js `#attempts`). mpv's
  // ytdl_hook is only the fallback path now, but when it runs it should not have to
  // re-fetch the challenge-solver scripts, and its default cache location in the
  // add-on's container is not persistent.
  if (process.env.YTCR_YTDLP_CACHE_DIR) {
    rawOptions.push(`cache-dir=${process.env.YTCR_YTDLP_CACHE_DIR}`);
  }

  // NOTE: the remote cipher server (YTCR_CIPHER_URL) is deliberately NOT passed to
  // mpv. yt-dlp picks one JS-challenge provider by preference and the plugin
  // registers none, so any builtin runtime — which mpv needs as its last-resort
  // path — outranks it and the option would be inert. Remote solving happens in
  // resolver.js, which offers the providers one at a time; this path stays local
  // on purpose (see resolver.js #attempts).

  // Cookies: needed for Premium/ad-free and, increasingly, to get a stream
  // at all. Read *per track*, so a freshly provisioned jar takes effect on the
  // next song with no restart. Only added when the file exists, so a missing jar
  // degrades to anonymous resolution instead of failing everything.
  const cookies = process.env.YTCR_COOKIES;
  if (cookies) {
    if (existsSync(cookies)) {
      rawOptions.push(`cookies=${cookies}`);
    }
    else {
      // Deliberately loud: this is the difference between "plays" and "every
      // track fails", and it is invisible otherwise.
      console.warn(`[ytcr] YTCR_COOKIES=${cookies} does not exist — resolving anonymously. `
        + 'Provision it with firmware/pi-ytmusic/push_cookies.py');
    }
  }
  for (const opt of rawOptions) {
    args.push(`--ytdl-raw-options-append=${opt}`);
  }
  if (process.env.YTCR_MPV_EXTRA_ARGS) {
    args.push(...process.env.YTCR_MPV_EXTRA_ARGS.split(' ').filter(Boolean));
  }
  return args;
}

/**
 * Where the resolver daemon's Python lives.
 *
 * Derived from `YTCR_YTDL_PATH` rather than configured: both deployments install
 * yt-dlp into a venv (`/opt/ytdlp` in the add-on, `~/.local/share/pi-ytmusic-venv`
 * on the Pi), and the interpreter that can `import yt_dlp` is by definition the one
 * next to that venv's `yt-dlp` — not whatever `python3` is first on PATH, which in
 * the add-on's container is the system Python with no yt-dlp in it.
 */
function daemonPython() {
  if (process.env.YTCR_YTDLP_PYTHON) {
    return process.env.YTCR_YTDLP_PYTHON;
  }
  if (!process.env.YTCR_YTDL_PATH) {
    return null;
  }
  return path.join(path.dirname(process.env.YTCR_YTDL_PATH), 'python3');
}

/**
 * The `node` binary the resident JS-challenge worker should run on, or null.
 *
 * Taken from `YTCR_JS_RUNTIME`, which is what yt-dlp is told to solve challenges with:
 * `node` in the add-on, `node:/home/…/node22/bin/node` on the Pi (Raspbian's node 20 is
 * rejected by yt-dlp, hence the private tarball). The worker is node-specific — it
 * speaks node's stdin/permission flags — so a box configured for `quickjs` gets no
 * worker and keeps yt-dlp's own path.
 */
function jscResidentNode() {
  if (process.env.YTCR_JSC_RESIDENT === '0') {
    return null;
  }
  const runtime = process.env.YTCR_JS_RUNTIME || 'quickjs';
  if (runtime !== 'node' && !runtime.startsWith('node:')) {
    return null;
  }
  return runtime.startsWith('node:') ? runtime.slice('node:'.length) : 'node';
}

/**
 * The MpvClient, visible to the top-level error handler. An mpv spawned before a
 * later startup step failed has to be killed on the way out, or it stays attached
 * to `ytm-out` — mixing into the RTP stream with nothing left to control it, and
 * `Restart=always` then stacks another one on top of it every few seconds.
 */
let mpvClient = null;
/** Likewise the resolver daemon: a child that outlives a failed startup. */
let ytdlpDaemon = null;

async function main() {
  const socketPath = process.env.YTCR_MPV_SOCKET
    || `${process.env.XDG_RUNTIME_DIR || '/tmp'}/ytmusic-mpv.sock`;

  // Two DISTINCT names on purpose: per the library, `name` is what a sender shows
  // when it found us over DIAL and `screenName` when it found us through manual
  // pairing ("Link with TV code"). Keeping them different means the picker itself
  // tells you which path worked — a free diagnostic.
  const deviceName = process.env.YTCR_DEVICE_NAME || `Musik (${os.hostname()})`;
  const screenName = process.env.YTCR_SCREEN_NAME || `${deviceName} [code]`;

  const dialPort = Number(process.env.YTCR_DIAL_PORT || 8099);
  const audioDevice = process.env.YTCR_AUDIO_DEVICE || 'pipewire/ytm-out';
  const bindAddress = pickBindAddress(console);

  const mpv = new MpvClient({
    binary: process.env.YTCR_MPV_BINARY || 'mpv',
    args: buildMpvArgs(),
    socketPath,
    logger: console, // upgraded to the receiver's logger before start()
  });
  mpvClient = mpv;

  // Now-playing reporting to the add-on (metadata.js). Off unless the add-on host
  // is configured: this role is otherwise a pure RTP sender that talks to nobody,
  // and it must stay able to run that way.
  // Where the audio-router add-on's API lives. Also what the admin page talks to,
  // so it is no longer only about metadata — `YTCR_REPORT_METADATA=false` turns the
  // *reporting* off while leaving the host known (the add-on's `report_metadata`
  // option). Unset means on, which is what the Pi's unit relies on.
  const addonHost = process.env.YTCR_ADDON_HOST;
  const metadata = addonHost && process.env.YTCR_REPORT_METADATA !== 'false'
    ? new MetadataReporter({
      host: addonHost,
      apiPort: Number(process.env.YTCR_ADDON_API_PORT || 8099),
      rtpPort: Number(process.env.YTCR_RTP_PORT || 46001),
      logger: console,
    })
    : null;
  // Pre-resolve upcoming tracks (resolver.js). Uses the same yt-dlp, runtime and
  // cookies as mpv's ytdl_hook, so a prefetched URL is exactly what mpv would have
  // resolved — it just happens while the previous track is still playing.
  const resolver = new Resolver({
    ytdlp: process.env.YTCR_YTDL_PATH,
    // One anonymous VISIONOS `/player` request before yt-dlp (visionos.js): ~0.1 s
    // instead of seconds when it works, a fall-through to yt-dlp when it does not.
    // `YTCR_FAST_RESOLVE=0` sends every track straight to yt-dlp, which is the switch
    // to reach for if YouTube stops serving that client.
    fast: process.env.YTCR_FAST_RESOLVE !== '0' ? new VisionOsResolver({ logger: console }) : null,
    cookies: process.env.YTCR_COOKIES && existsSync(process.env.YTCR_COOKIES)
      ? process.env.YTCR_COOKIES : null,
    jsRuntime: process.env.YTCR_JS_RUNTIME || 'quickjs',
    format: process.env.YTCR_FORMAT || 'bestaudio/best',
    cipherUrl: process.env.YTCR_CIPHER_URL || null,
    cipherTimeout: Number(process.env.YTCR_CIPHER_TIMEOUT || 8),
    potUrl: process.env.YTCR_POT_URL || null,
    // `YTCR_CLIENT_LADDER=none` disables the extra client attempts; a comma-separated
    // list replaces them (valid names: web, web_safari, web_embedded, web_music,
    // web_creator, android, android_vr, ios, mweb, tv, tv_downgraded, tv_simply).
    ...(process.env.YTCR_CLIENT_LADDER
      ? { clientLadder: process.env.YTCR_CLIENT_LADDER === 'none'
        ? [] : process.env.YTCR_CLIENT_LADDER.split(',').map((c) => c.trim()).filter(Boolean) }
      : {}),
    // yt-dlp's `player_skip`: the default skips the watch page and `/next`, which
    // playback never reads. `none` restores the full path; any other value replaces it.
    ...(process.env.YTCR_PLAYER_SKIP
      ? { playerSkip: process.env.YTCR_PLAYER_SKIP === 'none' ? null : process.env.YTCR_PLAYER_SKIP }
      : {}),
    cacheDir: process.env.YTCR_YTDLP_CACHE_DIR || null,
  });

  // The long-lived yt-dlp (ytdlp.js). Optional in both directions: no yt-dlp path
  // means no resolver at all, and a daemon that fails to start leaves the resolver
  // spawning per track — the behaviour before it existed. Nothing here may abort
  // startup, because a slow resolver is a worse outcome than an undiscoverable
  // receiver.
  const python = daemonPython();
  if (resolver.enabled && python && process.env.YTCR_YTDLP_DAEMON !== '0') {
    ytdlpDaemon = new YtdlpDaemon({
      python,
      socketPath: process.env.YTCR_YTDLP_SOCKET
        || `${process.env.XDG_RUNTIME_DIR || '/tmp'}/ytmusic-ytdlp.sock`,
      modes: resolver.daemonModes,
      prewarm: process.env.YTCR_YTDLP_PREWARM !== '0',
      jscResident: jscResidentNode(),
      jscPreprocessedCache: process.env.YTCR_YTDLP_PREPROCESSED_CACHE !== '0',
      logger: console, // upgraded to the receiver's logger below
    });
  }

  // What YouTube Music calls things, and the lists this receiver played. Both work
  // without a phone, which is the point: they are what the control API is made of.
  // The catalogue only answers once the resolver daemon runs (it owns the cookie jar).
  const catalogue = new Catalogue({ logger: console });
  const history = new PlayHistory({ dir: process.env.YTCR_STATE_DIR || process.cwd(), logger: console });

  // Played songs on disk (audiocache.js), so a song heard before starts from a file. Off
  // unless a directory is configured — the add-on sets one in /data; on the Pi's SD card
  // it is an explicit choice. `YTCR_AUDIO_CACHE_MB=0` turns it off there too.
  const cacheMb = Number(process.env.YTCR_AUDIO_CACHE_MB ?? 1024);
  let cache = null;
  if (process.env.YTCR_AUDIO_CACHE_DIR && cacheMb > 0) {
    cache = new AudioCache({ dir: process.env.YTCR_AUDIO_CACHE_DIR, maxBytes: cacheMb * 1024 * 1024, logger: console });
    try {
      await cache.init();
    }
    catch (e) {
      console.warn(`[audiocache] ${process.env.YTCR_AUDIO_CACHE_DIR} is unusable (${e.message}) — every song streams`);
      cache = null;
    }
  }

  // The auto-stop (playlimit.js): its limit is set on the admin page and kept next to
  // the play history, so it survives restarts.
  const playLimit = new PlayLimit({
    file: path.join(process.env.YTCR_STATE_DIR || process.cwd(), 'settings.json'),
    logger: console,
  }).load();

  // What the admin page lists live: every command, where it came from, and what came of it.
  const activity = new Activity();

  // Before the receiver exists: a YouTube Music phone must pair with the YouTube Music
  // screen, or it gets no playback state back at all (dialtheme.js).
  // What the Lounge screen reports about itself, from `screen.json` when there is one
  // (screenidentity.js) — the values the library hardcodes.
  // Autoplay for every remote. yt-cast-receiver enables it only when every connected remote
  // advertises `atp`, and neither YouTube Music's web player (`que,mlm`) nor its phone app
  // does — so a list ran out and stopped, and the web player, which casts one song at a
  // time and keeps its autoplay list to itself, had nothing after the song it cast. Both
  // show an autoplay switch of their own; turning it off reaches us as `setAutoplayMode`.
  Sender.prototype.supportsAutoplay = function supportsAutoplay() {
    return true;
  };
  // Reports the receiver sends on its own must not acknowledge Lounge messages it has not
  // received, or remotes stop following after its first song change (loungeack.js).
  await acknowledgeHonestly({ logger: console });
  // YouTube refuses a screen's session without its screen id secret, which the library
  // neither asks for nor sends (screensecret.js).
  await sendScreenSecrets({
    file: path.join(process.env.YTCR_STATE_DIR || process.cwd(), 'screen-secrets.json'),
    logger: console,
  });
  await overrideScreenIdentity(path.join(process.env.YTCR_STATE_DIR || process.cwd(), 'screen.json'),
    { logger: console });
  await routeMusicLaunches({
    logger: console,
    onReroute: (r) => activity.info('YouTube Music phone paired with the YouTube Music screen',
      { source: SOURCES.PHONE, detail: `its DIAL launch named theme '${r.from}'; the phone itself binds as 'm'` }),
  });

  // The connected remotes' apps (`android.m-phone-…`, `web`…), for the volume step: a
  // small change counts as a button press only while every remote is a phone app.
  const senderApps = new Map();
  const onlyPhones = () => senderApps.size > 0 && [ ...senderApps.values() ].every((app) => /^(android|ios)/.test(app ?? ''));

  const player = new MpvPlayer(mpv, metadata, resolver,
    { catalogue, history, cache, limit: playLimit, activity, buttonSenders: onlyPhones });

  // Keeps yt-dlp current (ytdlpupdate.js): the admin page's button, a check shortly after
  // start that the daemon runs the installed version, and — when YTCR_YTDLP_AUTO_UPDATE_HOURS
  // is set, as the add-on does — a periodic upgrade, because this process runs for weeks.
  const updater = new YtdlpUpdater({
    python,
    ytdlp: process.env.YTCR_YTDL_PATH,
    daemon: () => ytdlpDaemon,
    activity,
    autoUpdateHours: Number(process.env.YTCR_YTDLP_AUTO_UPDATE_HOURS || 0),
    logger: console,
  });

  const receiver = new YouTubeCastReceiver(player, {
    dial: {
      port: dialPort,
      ...(bindAddress ? { bindToAddresses: [ bindAddress ] } : {}),
    },
    device: { name: deviceName, screenName },
    // Next/previous from the list the phone sent (castqueue.js). The library's own
    // handler asks YouTube anonymously, cannot see private lists or Liked Music, and so
    // ended those casts after their first song.
    app: { playlistRequestHandler: new CastQueueHandler({ catalogue }) },
    logLevel: process.env.YTCR_LOG_LEVEL || 'info',
  });
  mpv.setLogger(receiver.logger);
  resolver.setLogger?.(receiver.logger);
  ytdlpDaemon?.setLogger(receiver.logger);
  catalogue.setLogger(receiver.logger);
  cache?.setLogger(receiver.logger);
  playLimit.setLogger(receiver.logger);
  history.setLogger(receiver.logger);
  updater.setLogger(receiver.logger);
  metadata?.attach(mpv);

  /** The phone currently driving us, for the admin page to show. Kept from the
   *  events rather than read out of the library, because these are the same two
   *  moments the log already reports. */
  let connectedSender = null;

  receiver.on('senderConnect', (sender) => {
    // Fresh session state for the first track. It expires in minutes (see
    // MAX_WARM_AGE_S), and the first play after a connect is the resolve least able to
    // absorb a retry — the user is waiting on it with nothing prefetched.
    ytdlpDaemon?.refresh('sender connected');
    senderApps.set(sender.id, sender.app ?? null);
    const isYtMusic = sender.client?.key === Constants.CLIENTS.YTMUSIC.key;
    connectedSender = {
      name: sender.name,
      client: sender.client?.name ?? null,
      yt_music: isYtMusic,
      since: Date.now(),
    };
    activity.info(`Phone connected: ${sender.name}`, { source: SOURCES.PHONE, detail: sender.client?.name ?? null });
    receiver.logger.info(
      `[ytcr] sender connected: ${sender.name}` +
      `${sender.client?.name ? ` (${sender.client.name})` : ''}` +
      `${isYtMusic ? ' — YouTube Music' : ''}`);
  });
  receiver.on('senderDisconnect', (sender) => {
    senderApps.delete(sender.id);
    connectedSender = null;
    activity.info(`Phone disconnected: ${sender.name}`, { source: SOURCES.PHONE });
    receiver.logger.info(`[ytcr] sender disconnected: ${sender.name}`);
  });
  // What the phone is told when the receiver changes song by itself (a song ended, an
  // unplayable one was skipped): the library sends `nowPlaying` with exactly these fields,
  // and a phone that keeps showing the old song is otherwise impossible to tell apart from
  // one that was never told. Changes a phone asked for carry its AID and are left out.
  player.on('state', ({ AID, current, previous }) => {
    if (!connectedSender || (AID !== undefined && AID !== null)) {
      return;
    }
    const now = current?.queue?.current;
    const was = previous?.queue?.current;
    if (!now || (was && was.id === now.id && was.context?.index === now.context?.index
      && previous.queue.id === current.queue.id)) {
      return;
    }
    const c = now.context ?? {};
    const title = catalogue.track(now.id)?.title;
    activity.info(`Told the phone: now playing ${title ? `“${title}”` : now.id}`, {
      detail: `nowPlaying ${now.id}, list ${c.playlistId ?? 'none'}, index ${c.index ?? 'none'}`
        + `${c.params ? ', params' : ''}${c.ctt ? ', ctt' : ''}`,
      videoId: now.id,
    });
  });
  receiver.on('error', (error) => {
    receiver.logger.error('[ytcr] receiver error:', error);
  });

  await mpv.start();
  if (ytdlpDaemon) {
    // Started before the receiver so its prewarm resolve overlaps with becoming
    // discoverable. If a cast arrives while the prewarm is still running, the first
    // track waits behind it on the mode's lock rather than starting a second cold
    // extraction beside it — measured: 2.0 s wall for a 1.1 s resolve that queued.
    //
    // Attached whether or not this first start works. A daemon that exits on the way up
    // respawns by itself — on 2026-12-06 its first import met a yt-dlp being upgraded
    // underneath it and died, and three seconds later it was ready — while the resolver
    // and the catalogue only ever use it while it runs. Dropping it here left the
    // receiver resolving per track, without playlists, next to a daemon that was fine.
    resolver.setDaemon(ytdlpDaemon);
    catalogue.setDaemon(ytdlpDaemon);
    try {
      await ytdlpDaemon.start();
    }
    catch (e) {
      receiver.logger.warn(
        `[ytcr] resolver daemon did not start (${e.message}) — resolving with one yt-dlp per track `
        + 'until it is up again; playlists without a phone need it too');
    }
  }
  await receiver.start();
  updater.start();

  // The admin page (admin.js): the RTP source on the router and the cookie jar,
  // which are the two things outside the phone's app that decide whether a cast is
  // audible. Only when a port is set — in the add-on that is ingress, so Home
  // Assistant has authenticated the visitor; on the Pi it is opt-in, because this
  // page writes a Google credential and nothing there asks who is asking.
  const admin = startAdmin({
    port: Number(process.env.YTCR_ADMIN_PORT) || null,
    bind: process.env.YTCR_ADMIN_BIND || undefined,
    device: {
      name: deviceName,
      screenName,
      dialPort,
      bindAddress,
      // `pipewire/ytm-out` is an mpv device spec; the node name is the part the
      // PipeWire graph knows it by.
      sinkName: audioDevice.replace(/^pipewire\//, ''),
    },
    router: {
      host: addonHost ?? '127.0.0.1',
      apiPort: Number(process.env.YTCR_ADDON_API_PORT || 8099),
    },
    rtpPort: Number(process.env.YTCR_RTP_PORT || 46001),
    jar: {
      file: process.env.YTCR_COOKIES,
      // The jar helper is pure stdlib, so any python3 will do — unlike the resolver
      // daemon, which needs the venv's interpreter to import yt_dlp.
      python: process.env.YTCR_ADMIN_PYTHON || 'python3',
      ytdlp: process.env.YTCR_YTDL_PATH,
      jsRuntime: process.env.YTCR_JS_RUNTIME || 'quickjs',
      probeUrl: process.env.YTCR_PROBE_URL || null,
    },
    probes: {
      mpv,
      resolverDaemon: () => !!ytdlpDaemon,
      sender: () => connectedSender,
    },
    playLimit,
    activity,
    volume: { get: () => player.getVolume(), set: (v) => player.setVolume(v) },
    maintenance: {
      // What restarting the add-on did for the resolver, without stopping the song: the
      // fast path's visitor, every cached URL and verdict, and the yt-dlp process.
      resetResolver: resolver.enabled ? async () => {
        resolver.reset();
        const restarted = ytdlpDaemon?.restart('reset from the admin page') ?? false;
        activity.ok('Resolver reset', { detail: `fresh VISIONOS visitor, cached URLs dropped${restarted ? ', yt-dlp restarted' : ''}` });
      } : null,
      updater,
      loadedYtdlp: () => ytdlpDaemon?.version ?? null,
      // Through the Supervisor, which only the add-on has (config.yaml `hassio_api`). The
      // Pi's systemd unit restarts on exit, but that page is opt-in and has no button.
      restartAddon: process.env.SUPERVISOR_TOKEN ? async () => {
        const res = await fetch('http://supervisor/addons/self/restart', {
          method: 'POST',
          headers: { Authorization: `Bearer ${process.env.SUPERVISOR_TOKEN}` },
        });
        if (!res.ok) {
          throw new Error(`the Supervisor answered HTTP ${res.status}`);
        }
      } : null,
    },
    logger: receiver.logger,
  });

  // The control API (control.js): Home Assistant's way to play, pause, skip and start a
  // playlist without a phone. Off unless a port is set. Loopback by default — in the
  // add-on, Home Assistant and the router are on this host, and the API has no
  // authentication. The URL announced to the router is what Home Assistant will call,
  // so a LAN bind announces the LAN address the DIAL server uses.
  const controlPort = Number(process.env.YTCR_CONTROL_PORT) || null;
  const controlBind = process.env.YTCR_CONTROL_BIND || '127.0.0.1';
  const controlHost = [ '0.0.0.0', '::' ].includes(controlBind) ? (bindAddress ?? '127.0.0.1') : controlBind;
  const control = startControl({
    port: controlPort,
    bind: controlBind,
    advertisedUrl: process.env.YTCR_CONTROL_URL || `http://${controlHost}:${controlPort}`,
    controller: new Controller({
      player,
      catalogue,
      history,
      activity,
      sender: () => connectedSender,
      info: { name: deviceName, rtpPort: Number(process.env.YTCR_RTP_PORT || 46001) },
    }),
    // Announced where the now-playing reports go; without a router there is no one to tell.
    router: addonHost
      ? { host: addonHost, apiPort: Number(process.env.YTCR_ADDON_API_PORT || 8099),
        rtpPort: Number(process.env.YTCR_RTP_PORT || 46001) }
      : null,
    logger: receiver.logger,
  });

  receiver.logger.info(
    `[ytcr] ready — DIAL name "${deviceName}" on ${bindAddress ?? 'all interfaces'}:${dialPort}, ` +
    `audio -> ${audioDevice}` +
    (metadata ? `, metadata -> ${addonHost}` : ', metadata reporting off') +
    (ytdlpDaemon ? ', resolver: long-lived yt-dlp' : ', resolver: yt-dlp per track') +
    (control ? `, control API on :${controlPort}` : ', control API off'));

  let stopping = false;
  const shutdown = async (signal) => {
    if (stopping) {
      return;
    }
    stopping = true;
    receiver.logger.info(`[ytcr] ${signal} — shutting down`);
    // First, so a page mid-refresh cannot hold the process open past its answer.
    admin?.close();
    updater.stop();
    // Withdraws the announcement, so Home Assistant marks the source unavailable now
    // rather than when the router's TTL runs out.
    await control?.close().catch(() => {});
    try {
      await receiver.stop();
    }
    catch (e) {
      receiver.logger.warn(`[ytcr] receiver stop failed: ${e.message}`);
    }
    // Leave the add-on with a cleared entry rather than a track that stopped
    // playing when this service did.
    metadata?.stopped();
    metadata?.close();
    await mpv.stop();
    await ytdlpDaemon?.stop();
    process.exit(0);
  };
  process.on('SIGTERM', () => void shutdown('SIGTERM'));
  process.on('SIGINT', () => void shutdown('SIGINT'));
}

main().catch(async (e) => {
  if (e instanceof AlreadyRunningError) {
    // An operator mistake (a second service, or a dev harness against the live
    // one), not a crash — so no stack trace. `Restart=always` will keep retrying
    // every RestartSec, which is both cheap (the lock fails before mpv is
    // spawned) and the behaviour you want: the service recovers by itself as
    // soon as whatever held the lock exits.
    console.error(`[ytcr] not starting: ${e.message}`);
  }
  else {
    console.error('[ytcr] fatal:', e);
  }
  try {
    await mpvClient?.stop();
    await ytdlpDaemon?.stop();
  }
  catch { /* best effort on the way out */ }
  process.exit(1);
});
