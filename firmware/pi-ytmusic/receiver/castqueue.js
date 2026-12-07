/**
 * Next and previous for a cast queue, from the list the phone sent.
 *
 * WHY THIS EXISTS
 * ---------------
 * yt-cast-receiver's `Playlist` asks its request handler for the neighbours of the current
 * track, and the library's `DefaultPlaylistRequestHandler` answers by asking YouTube's
 * `/next` — anonymously, as a 2023 TV client — for the autoplay set of that video *in that
 * playlist*. An anonymous request cannot see a private playlist or Liked Music (`LM`), so
 * for exactly the lists people cast from their own library the answer has no neighbours,
 * `next` stays null, and the session stops after the first song. Measured: `next: null` for
 * `LM`, while a public mix answered fine — which is why it went unnoticed.
 *
 * The phone already sent the list: the Lounge `setPlaylist` message carries the queue's
 * video ids, which the `Playlist` keeps as `videoIds`. So the neighbours come from there,
 * without a request. Only past the end of that list — where YouTube would autoplay
 * something — is the library's handler asked, and after it the receiver's own catalogue,
 * which uses the cookie jar and therefore sees private lists too.
 */

import { DefaultPlaylistRequestHandler, PlaylistRequestHandler } from 'yt-cast-receiver';

/** How long a song's radio is reused for the songs that follow it, before it is asked again. */
const RADIO_TTL_MS = 15 * 60 * 1000;

export default class CastQueueHandler extends PlaylistRequestHandler {
  #fallback;
  #catalogue;
  /** The last radio fetched: `{ seed, at, ids }` — see `#fromRadio`. */
  #radio = null;

  /**
   * @param fallback  the handler asked past the end of the phone's list (the library's,
   *                  by default), i.e. for autoplay.
   * @param catalogue catalogue.js, asked when the fallback has no next either; optional.
   */
  constructor({ fallback = new DefaultPlaylistRequestHandler(), catalogue = null } = {}) {
    super();
    this.#fallback = fallback;
    this.#catalogue = catalogue;
  }

  setLogger(logger) {
    super.setLogger(logger);
    this.#fallback.setLogger(logger);
  }

  async getPreviousNextVideos(target, playlist) {
    const ids = playlist?.videoIds ?? [];
    const at = indexOf(ids, target);
    // `params` and `ctt` belong to the list the phone cast, not to one song, and every
    // `nowPlaying` the library sends repeats them from the current entry's context. The
    // library's own handler fills them in for each neighbour (from YouTube's `/next`);
    // built from the phone's list, a neighbour has to inherit them, or the first song the
    // receiver advances to on its own is announced without them.
    const listContext = {
      ...(playlistIdOf(playlist, target) ? { playlistId: playlistIdOf(playlist, target) } : {}),
      ...(target?.context?.params ? { params: target.context.params } : {}),
      ...(target?.context?.ctt ? { ctt: target.context.ctt } : {}),
    };
    const neighbour = (i) => (i >= 0 && i < ids.length
      ? { id: ids[i], client: target.client, context: { ...listContext, index: i } }
      : null);
    const previous = neighbour(at - 1);
    const next = at >= 0 ? neighbour(at + 1) : null;
    if (next) {
      this.logger.debug(`[castqueue] ${target.id}: next ${next.id} from the phone's list (#${at + 2} of ${ids.length})`);
      return { previous, next };
    }

    // The end of the list the phone sent, or a target that is not in it: what plays next
    // is YouTube's call (autoplay), so ask it.
    let fromFallback = { previous: null, next: null };
    try {
      fromFallback = await this.#fallback.getPreviousNextVideos(target, playlist);
    }
    catch (e) {
      this.logger.warn(`[castqueue] autoplay lookup for ${target.id} failed: ${e.message}`);
    }
    // A song the radio continued with goes on with the radio, not with a catalogue lookup
    // of a list it is not in.
    const fromRadio = at < 0 && !!this.#radio?.ids.includes(target?.id);
    let after = fromFallback?.next ?? (at < 0 && !fromRadio ? await this.#fromCatalogue(target, playlist) : null);
    if (!after) {
      const index = at >= 0 ? at + 1 : (Number.isInteger(target?.context?.index) ? target.context.index + 1 : ids.length);
      after = await this.#fromRadio(target, ids, { ...listContext, index });
    }
    return { previous: previous ?? fromFallback?.previous ?? null, next: after };
  }

  /**
   * What follows `target` in its radio (`RDAMVM<id>`), as the signed-in catalogue sees it:
   * the song YouTube Music's own autoplay would play.
   *
   * Needed at the end of every list the web player casts. It casts one song at a time, so
   * the list the receiver gets is only what has been cast so far, and it leaves what comes
   * next to the receiver — its own autoplay queue never reaches the receiver. Without this
   * the receiver stopped after each song, and a "next" on the web page had nothing to go to
   * (2026-12-07). A song from the list is skipped, so the radio does not repeat it.
   *
   * One radio serves the songs it continues with, for RADIO_TTL_MS, so that walking down
   * it costs one request rather than one per song.
   */
  async #fromRadio(target, ids, context) {
    if (!target?.id || !this.#catalogue?.available) {
      return null;
    }
    let radio = this.#radio;
    const fresh = radio && Date.now() - radio.at < RADIO_TTL_MS && radio.ids.includes(target.id);
    if (!fresh) {
      try {
        const page = await this.#catalogue.queue(`RDAMVM${target.id}`, target.id);
        radio = { seed: target.id, at: Date.now(), ids: (page.items ?? []).map((t) => t.video_id).filter(Boolean) };
        this.#radio = radio;
      }
      catch (e) {
        this.logger.warn(`[castqueue] could not fetch the radio of ${target.id}: ${e.message}`);
        return null;
      }
    }
    const from = radio.ids.indexOf(target.id);
    const nextId = radio.ids.slice(from + 1).find((id) => id !== target.id && !ids.includes(id));
    if (!nextId) {
      return null;
    }
    this.logger.debug(`[castqueue] ${target.id}: next ${nextId} from its radio (end of the cast list)`);
    return { id: nextId, client: target.client, context };
  }

  /**
   * The track after `target` in its playlist, as the signed-in catalogue sees it. Only
   * for a target missing from the phone's list: at the *end* of a list there is nothing
   * after it, and the catalogue would only confirm that with a request.
   */
  async #fromCatalogue(target, playlist) {
    const playlistId = playlistIdOf(playlist, target);
    if (!playlistId || !this.#catalogue?.available) {
      return null;
    }
    try {
      const page = await this.#catalogue.queue(playlistId, target.id);
      const items = page.items ?? [];
      const at = items.findIndex((t) => t.video_id === target.id);
      const after = at >= 0 ? items[at + 1] : null;
      return after ? { id: after.video_id, client: target.client, context: { playlistId, index: at + 1 } } : null;
    }
    catch (e) {
      this.logger.warn(`[castqueue] could not look up what follows ${target.id} in ${playlistId}: ${e.message}`);
      return null;
    }
  }

  reset() {
    this.#fallback.reset();
  }
}

/**
 * Where `target` is in the phone's list. Its own `context.index` decides when it agrees
 * with the list, because a playlist may hold the same song twice and `indexOf` would
 * always find the first.
 */
function indexOf(ids, target) {
  const claimed = target?.context?.index;
  if (Number.isInteger(claimed) && ids[claimed] === target.id) {
    return claimed;
  }
  return ids.indexOf(target?.id);
}

function playlistIdOf(playlist, target) {
  return target?.context?.playlistId ?? playlist?.id ?? null;
}
