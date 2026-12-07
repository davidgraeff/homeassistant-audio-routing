/**
 * Acknowledge only what the Lounge server has delivered.
 *
 * Every message a screen sends carries `AID`, the id of the last message it received on
 * its back channel. yt-cast-receiver answers a remote's command with that command's id,
 * which is right — but a report nobody asked for (the receiver moved on to the next song,
 * a seek settled) it sends with its last id and then *adds one* to it, so each such report
 * acknowledges a message the server has not sent yet. The first report after a song change
 * still went out with a true id and arrived; from the second on the session was ahead of
 * itself, and YouTube Music's web player applied nothing more — it showed the next song as
 * loading forever, and its own commands stopped reaching the receiver (2026-12-07). Playlet
 * sends the id it last received, every time.
 *
 * So the increment is undone after each such send. The library exports neither BindParams
 * nor an option for this, so `toQueryString` is wrapped on the class, imported from the
 * file the library itself uses.
 */

import path from 'path';
import { fileURLToPath, pathToFileURL } from 'url';

/** `toQueryString` that leaves the acknowledged id as it found it on an unprompted send. */
export function honestAck(original) {
  const wrapped = function (type, AID, ...rest) {
    const acked = this.AID;
    const query = original.call(this, type, AID, ...rest);
    if (type === 'sendMessage' && !AID) {
      this.AID = acked;
    }
    return query;
  };
  wrapped.honestAck = true;
  return wrapped;
}

/** Wrap BindParams once. Returns false when the library's layout changed. */
export async function acknowledgeHonestly({ logger = console } = {}) {
  let BindParams;
  try {
    const dist = path.dirname(fileURLToPath(import.meta.resolve('yt-cast-receiver')));
    ({ default: BindParams } = await import(pathToFileURL(path.join(dist, 'lib', 'app', 'BindParams.js')).href));
  }
  catch (e) {
    logger.warn(`[loungeack] cannot reach yt-cast-receiver's BindParams (${e.message}) — `
      + 'remotes stop following after the receiver changes song by itself');
    return false;
  }
  const original = BindParams?.prototype?.toQueryString;
  if (typeof original !== 'function') {
    logger.warn('[loungeack] yt-cast-receiver\'s BindParams has no toQueryString — acknowledgements left as they are');
    return false;
  }
  if (!original.honestAck) {
    BindParams.prototype.toQueryString = honestAck(original);
  }
  return true;
}
