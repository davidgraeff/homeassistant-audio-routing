/**
 * Pair the YouTube Music app with the receiver's YouTube Music screen.
 *
 * yt-cast-receiver keeps one Lounge screen per client — YouTube (theme `cl`) and YouTube
 * Music (theme `m`) — and pairs a phone that launches it over DIAL with the screen whose
 * theme the launch names. The YouTube Music app (android 9.30, 2026-12) launches with
 * `theme=cl&topic=music`, so it was paired with the *YouTube* screen while itself binding
 * with theme `m`. YouTube's Lounge server lets such a phone send commands — play, volume —
 * but never passes it what the screen reports: no position, no state, no song change, and
 * a pause button that does nothing because the phone never learns that anything plays.
 * A remote binding to that screen is told why: `unmatchingTheme` with theme `m`, and
 * `reconnectingSenderDoesNotMatchLastManualConnectedSenderTheme` with theme `cl`.
 *
 * So a launch that says `topic=music` is routed to the YouTube Music screen. The library
 * has no option for this; its `YouTubeApp` is not exported either, so `launch` is wrapped
 * on the class itself, imported from the same file the library uses (one module instance).
 */

import path from 'path';
import { fileURLToPath, pathToFileURL } from 'url';

const MUSIC_THEME = 'm';

/**
 * The DIAL launch body to hand to the library: unchanged, except that a YouTube Music
 * launch (`topic=music`) names the YouTube Music theme. Returns `{ data, rerouted }`.
 */
export function musicLaunch(data) {
  const params = new URLSearchParams(Buffer.isBuffer(data) ? data.toString() : String(data ?? ''));
  if (params.get('topic') !== 'music' || params.get('theme') === MUSIC_THEME) {
    return { data, rerouted: false };
  }
  const from = params.get('theme');
  params.set('theme', MUSIC_THEME);
  return { data: params.toString(), rerouted: true, from };
}

/** Wrap `YouTubeApp.prototype.launch` once. Returns false when the library's layout changed. */
export async function routeMusicLaunches({ logger = console, onReroute = () => {} } = {}) {
  let YouTubeApp;
  try {
    const dist = path.dirname(fileURLToPath(import.meta.resolve('yt-cast-receiver')));
    ({ default: YouTubeApp } = await import(pathToFileURL(path.join(dist, 'lib', 'app', 'YouTubeApp.js')).href));
  }
  catch (e) {
    logger.warn(`[dialtheme] cannot reach yt-cast-receiver's YouTubeApp (${e.message}) — `
      + 'YouTube Music phones pair with the YouTube screen and get no playback state');
    return false;
  }
  if (typeof YouTubeApp?.prototype?.launch !== 'function') {
    logger.warn('[dialtheme] yt-cast-receiver\'s YouTubeApp has no launch() — not rerouting YouTube Music launches');
    return false;
  }
  if (YouTubeApp.prototype.launch.musicRouted) {
    return true;
  }
  const original = YouTubeApp.prototype.launch;
  const launch = function (data) {
    const routed = musicLaunch(data);
    if (routed.rerouted) {
      logger.info(`[dialtheme] YouTube Music launch named theme '${routed.from}' — pairing it with the YouTube Music screen`);
      onReroute(routed);
    }
    return original.call(this, routed.data);
  };
  launch.musicRouted = true;
  YouTubeApp.prototype.launch = launch;
  return true;
}
