/**
 * What the receiver was asked to do and what came of it, for the admin page.
 *
 * The container log has all of this and far more, which is the problem: "the phone
 * said play, the song was skipped, and here is why" is three lines among a hundred of
 * yt-dlp's. This keeps only those lines — a command, where it came from, and its
 * outcome — in a small ring the page polls.
 *
 * In memory only. A restart starting with an empty list is fine: the list is for "what
 * just happened", and the log keeps the history.
 */

/** Entries kept. A playlist that skips every song writes ~3 per song. */
const MAX_ENTRIES = 300;
/** Entries one poll returns at most, so a page opened late does not get them all at once. */
const MAX_PER_READ = 100;
/** Entries with the same `coalesce` key this close together become one (a volume drag). */
const COALESCE_MS = 5000;

/** Where a command came from. */
export const SOURCES = Object.freeze({
  PHONE: 'phone',
  HOME_ASSISTANT: 'home assistant',
  ADMIN: 'admin page',
  RECEIVER: 'receiver',
});

/** How an entry reads: a command, or the outcome of one. */
export const LEVELS = Object.freeze({
  COMMAND: 'command',
  OK: 'ok',
  INFO: 'info',
  WARN: 'warn',
  ERROR: 'error',
});

export default class Activity {
  #entries = [];
  #seq = 0;
  #max;

  constructor({ max = MAX_ENTRIES } = {}) {
    this.#max = max;
  }

  /**
   * Add one entry. `text` is a sentence for a person; `detail` (optional) is the
   * technical reason, shown smaller. Never throws: this is called from failure paths.
   *
   * `coalesce` (optional) merges a burst: when the newest entry has the same key and is
   * younger than COALESCE_MS, it is replaced. Every entry of one burst carries the same
   * `burst` (the seq of its first entry), so a reader drops whichever of them it shows —
   * it may have missed the ones in between. Seven volume presses read as one line.
   */
  record(level, text, { source = SOURCES.RECEIVER, detail = null, videoId = null, coalesce = null, stream = null } = {}) {
    const lastEntry = this.#entries.at(-1);
    let burst = null;
    if (coalesce && lastEntry?.coalesce === coalesce && lastEntry.stream === stream
      && Date.now() - lastEntry.at < COALESCE_MS) {
      this.#entries.pop();
      burst = lastEntry.burst;
    }
    this.#seq += 1;
    this.#entries.push({
      coalesce,
      burst: burst ?? this.#seq,
      seq: this.#seq,
      at: Date.now(),
      level,
      source,
      text: String(text),
      detail: detail === null || detail === undefined ? null : String(detail),
      video_id: videoId,
      stream,
    });
    if (this.#entries.length > this.#max) {
      this.#entries.splice(0, this.#entries.length - this.#max);
    }
    return this.#seq;
  }

  command(source, text, opts = {}) {
    return this.record(LEVELS.COMMAND, text, { ...opts, source });
  }

  ok(text, opts) {
    return this.record(LEVELS.OK, text, opts);
  }

  info(text, opts) {
    return this.record(LEVELS.INFO, text, opts);
  }

  warn(text, opts) {
    return this.record(LEVELS.WARN, text, opts);
  }

  error(text, opts) {
    return this.record(LEVELS.ERROR, text, opts);
  }

  /**
   * This log as one stream sees it: every entry recorded through the view carries that
   * stream's id, so one list can show all streams and still say which one each line is
   * about. Reading goes to the whole log.
   */
  forStream(stream) {
    const log = this;
    const tagged = (opts) => ({ ...opts, stream });
    return {
      record: (level, text, opts) => log.record(level, text, tagged(opts)),
      command: (source, text, opts) => log.command(source, text, tagged(opts)),
      ok: (text, opts) => log.ok(text, tagged(opts)),
      info: (text, opts) => log.info(text, tagged(opts)),
      warn: (text, opts) => log.warn(text, tagged(opts)),
      error: (text, opts) => log.error(text, tagged(opts)),
      since: (after) => log.since(after),
      forStream: (other) => log.forStream(other),
    };
  }

  /**
   * Entries newer than `after` (a `seq` from an earlier read; 0 = from the start),
   * oldest first, at most MAX_PER_READ — the newest ones when there are more.
   * `last` is the newest seq, for the next read.
   */
  since(after = 0) {
    const newer = this.#entries.filter((e) => e.seq > after);
    return { entries: newer.slice(-MAX_PER_READ), last: this.#seq };
  }
}

/** An Activity that records nothing, so callers need no null checks. */
export const NO_ACTIVITY = Object.freeze({
  record() { return 0; },
  command() { return 0; },
  ok() { return 0; },
  info() { return 0; },
  warn() { return 0; },
  error() { return 0; },
  since() { return { entries: [], last: 0 }; },
  forStream() { return NO_ACTIVITY; },
});
