/**
 * The extra streams as the admin page edits them: checked here, kept in the add-on's
 * options.
 *
 * The options are where they live (config.yaml `extra_streams`), not a file of our own,
 * so the add-on's Configuration tab and this page always show the same list, and
 * run.sh — which creates each stream's PipeWire sink before the receiver starts — reads
 * one place. That is also why a change takes a restart: a sink is made at start.
 *
 * The checks match what run.sh's streams.py would otherwise skip with a log line, so a
 * list saved here always starts every stream it names.
 */

import { streamId } from './streams.js';

/** As in streams.py: each extra costs an mpv, a DIAL server and two Lounge sessions. */
export const MAX_EXTRA_STREAMS = 8;
const MAX_NAME = 40;

/**
 * Check a list of `{name, rtp_port}` against itself and the first stream (`{name,
 * rtpPort}`). Returns `{ok: true, streams}` with the cleaned list (an empty port
 * dropped, so the add-on picks one), or `{ok: false, error}` with a sentence.
 */
export function validateExtraStreams(list, primary) {
  if (!Array.isArray(list)) {
    return { ok: false, error: 'expected a list of streams' };
  }
  if (list.length > MAX_EXTRA_STREAMS) {
    return { ok: false, error: `at most ${MAX_EXTRA_STREAMS} extra streams` };
  }
  const names = new Set([ String(primary.name).trim().toLowerCase() ]);
  const ids = new Set([ 'main' ]);
  const ports = new Set([ primary.rtpPort ]);
  const out = [];
  for (const [ i, entry ] of list.entries()) {
    const n = i + 1;
    const name = String(entry?.name ?? '').trim();
    if (!name) {
      return { ok: false, error: `stream ${n} has no name` };
    }
    if (name.length > MAX_NAME) {
      return { ok: false, error: `"${name.slice(0, 20)}…" is longer than ${MAX_NAME} characters` };
    }
    if (names.has(name.toLowerCase())) {
      return { ok: false, error: `the name "${name}" is used twice` };
    }
    const id = streamId(name);
    if (ids.has(id)) {
      return { ok: false, error: `"${name}" is too close to another stream's name (both become "${id}")` };
    }
    const stream = { name };
    const raw = entry?.rtp_port;
    if (raw !== undefined && raw !== null && raw !== '') {
      const port = Number(raw);
      if (!Number.isInteger(port) || port < 1024 || port > 65535) {
        return { ok: false, error: `"${name}": the RTP port must be a whole number from 1024 to 65535` };
      }
      if (ports.has(port)) {
        return { ok: false, error: `"${name}": RTP port ${port} is already used by another stream` };
      }
      ports.add(port);
      stream.rtp_port = port;
    }
    names.add(name.toLowerCase());
    ids.add(id);
    out.push(stream);
  }
  return { ok: true, streams: out };
}

/**
 * This add-on's options, through the Supervisor (config.yaml `hassio_api`). Every write
 * sends the whole options object, because the Supervisor replaces it as a whole.
 */
export class AddonOptions {
  #token;
  #base;

  constructor({ token = process.env.SUPERVISOR_TOKEN, base = 'http://supervisor' } = {}) {
    this.#token = token;
    this.#base = base;
  }

  get available() {
    return !!this.#token;
  }

  async #call(pathname, init = {}) {
    const res = await fetch(`${this.#base}${pathname}`, {
      ...init,
      headers: { Authorization: `Bearer ${this.#token}`, 'Content-Type': 'application/json', ...init.headers },
      signal: AbortSignal.timeout(10_000),
    });
    const body = await res.json().catch(() => ({}));
    if (!res.ok || body.result === 'error') {
      throw new Error(body.message || `the Supervisor answered HTTP ${res.status}`);
    }
    return body.data ?? {};
  }

  async extraStreams() {
    const info = await this.#call('/addons/self/info');
    return info.options?.extra_streams ?? [];
  }

  async setExtraStreams(streams) {
    const info = await this.#call('/addons/self/info');
    await this.#call('/addons/self/options', {
      method: 'POST',
      body: JSON.stringify({ options: { ...info.options, extra_streams: streams } }),
    });
  }
}
