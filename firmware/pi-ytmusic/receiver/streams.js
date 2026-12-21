/**
 * The streams this receiver runs: each one a cast target of its own.
 *
 * A stream is what the phone sees as one device in its cast list, and what the router
 * sees as one RTP source: its own DIAL server and Lounge screens, its own mpv playing
 * into its own PipeWire RTP sink, its own control API. Several of them let different
 * songs play on different speakers at once. Everything that is about YouTube rather
 * than about one cast — the resolver, the audio cache, the cookie jar, the catalogue,
 * keeping yt-dlp current — is shared, so a song cached by one stream starts from the
 * file on every other.
 *
 * `YTCR_STREAMS` (JSON, written by the add-on's run.sh) lists them. Without it there is
 * one stream, configured by the variables that always configured it, so the Pi's unit
 * and older add-on versions run as before.
 */

import path from 'path';

/** A stream's id: the part of its name the router and the state directory can use. */
export function streamId(name) {
  const id = String(name ?? '').toLowerCase().normalize('NFKD').replace(/[\u0300-\u036f]/g, '')
    .replace(/[^a-z0-9]+/g, '-')
    .replace(/^-+|-+$/g, '');
  return id || 'stream';
}

/**
 * The single stream the environment has always described. Its state stays where it
 * always was (the working directory), so the phone keeps recognising the device and
 * the screens it paired with survive the update.
 */
function legacyStream(env, hostname) {
  const name = env.YTCR_DEVICE_NAME || `Musik (${hostname})`;
  return {
    id: 'main',
    name,
    screenName: env.YTCR_SCREEN_NAME || `${name} [code]`,
    dialPort: Number(env.YTCR_DIAL_PORT || 8099),
    rtpPort: Number(env.YTCR_RTP_PORT || 46001),
    controlPort: Number(env.YTCR_CONTROL_PORT) || null,
    audioDevice: env.YTCR_AUDIO_DEVICE || 'pipewire/ytm-out',
    mpvSocket: env.YTCR_MPV_SOCKET || `${env.XDG_RUNTIME_DIR || '/tmp'}/ytmusic-mpv.sock`,
    stateDir: env.YTCR_STATE_DIR || process.cwd(),
    primary: true,
  };
}

/**
 * Every stream, the first one being the primary (the one the admin page opens on and
 * that keeps the original state). Throws on a configuration two streams cannot share,
 * because starting anyway would put two casts into one sink or one port.
 */
export function streamsFromEnv(env = process.env, hostname = 'receiver') {
  if (!env.YTCR_STREAMS) {
    return [ legacyStream(env, hostname) ];
  }
  let list;
  try {
    list = JSON.parse(env.YTCR_STREAMS);
  }
  catch (e) {
    throw new Error(`YTCR_STREAMS is not JSON: ${e.message}`);
  }
  if (!Array.isArray(list) || list.length === 0) {
    throw new Error('YTCR_STREAMS must list at least one stream');
  }
  const runtime = env.XDG_RUNTIME_DIR || '/tmp';
  const base = env.YTCR_STATE_DIR || process.cwd();
  const streams = list.map((s, i) => {
    const name = String(s.name ?? '').trim();
    if (!name) {
      throw new Error(`stream ${i + 1} has no name`);
    }
    const id = i === 0 ? 'main' : (s.id || streamId(name));
    const sink = s.sink || (i === 0 ? 'ytm-out' : `ytm-out-${id}`);
    return {
      id,
      name,
      screenName: s.screenName || `${name} [code]`,
      dialPort: Number(s.dialPort),
      rtpPort: Number(s.rtpPort),
      controlPort: Number(s.controlPort) || null,
      audioDevice: `pipewire/${sink}`,
      mpvSocket: i === 0 ? `${runtime}/ytmusic-mpv.sock` : `${runtime}/ytmusic-mpv-${id}.sock`,
      // The primary keeps the directory it always used; the others get one each, next to it.
      stateDir: i === 0 ? base : path.join(base, 'streams', id),
      primary: i === 0,
    };
  });
  checkDistinct(streams);
  return streams;
}

function checkDistinct(streams) {
  const seen = new Map();
  for (const s of streams) {
    for (const [ what, value ] of [ [ 'id', s.id ], [ 'name', s.name.toLowerCase() ], [ 'DIAL port', s.dialPort ],
      [ 'RTP port', s.rtpPort ], [ 'control port', s.controlPort ], [ 'sink', s.audioDevice ] ]) {
      if (what === 'control port' && !value) {
        continue;
      }
      if (what.endsWith('port') && !(Number.isInteger(value) && value > 0 && value < 65536)) {
        throw new Error(`stream "${s.name}" has no valid ${what} (${value})`);
      }
      const key = `${what}:${value}`;
      if (seen.has(key)) {
        throw new Error(`streams "${seen.get(key)}" and "${s.name}" have the same ${what} (${value})`);
      }
      seen.set(key, s.name);
    }
  }
}
