/**
 * The YouTube Music inputs the audio router asks this add-on to run.
 *
 * WHO OWNS WHAT
 * -------------
 * In the Home Assistant add-on the audio router owns the inputs: their names (what the
 * YouTube Music app lists when you tap cast), their auto-stop, and each one's node in
 * its PipeWire graph. This add-on owns everything about YouTube: the cast targets, the
 * resolver, the cookies, the cache. So the router lists the inputs (`GET /api/youtube`),
 * this module reads that list every few seconds, and the receiver starts, renames and
 * stops cast targets to match — no add-on restart, no options to edit here.
 *
 * Each input plays straight into the router's graph through the PipeWire socket the
 * router shares in /share; the list names that socket too.
 *
 * LOCAL STATE PER INPUT
 * ---------------------
 * A cast target has state of its own: the Lounge screens the phone paired with, its
 * DIAL and control ports, its auto-stop counter. `InputMap` keeps which router input
 * uses which state, in `inputs.json`. The input that took over the add-on's original
 * stream keeps that stream's state (`local: "main"`, the state directory's root), so the
 * phone still recognises it after the update; every other input gets `streams/<id>`.
 *
 * THE HAND-OVER
 * -------------
 * Before this, the add-on configured its streams in its own options and sent each one
 * to the router as RTP. On the first start without an `inputs.json`, `handOver` turns
 * each of those streams into a router input: the router's `adopt` keeps the RTP source's
 * id, label and routing; a stream the router had no source for is created afresh.
 */

import { EventEmitter } from 'events';
import fs from 'fs';
import path from 'path';

export const POLL_MS = 5000;
const TIMEOUT_MS = 3000;
/** Port pools. The first input keeps the add-on's original ports. */
export const DIAL_PORTS = [ 8098, ...Array.from({ length: 16 }, (_, i) => 8111 + i) ];
export const CONTROL_PORTS = [ 8094, ...Array.from({ length: 16 }, (_, i) => 8131 + i) ];

async function call(base, method, pathname, body) {
  const controller = new AbortController();
  const timer = setTimeout(() => controller.abort(), TIMEOUT_MS);
  try {
    const res = await fetch(`${base}${pathname}`, {
      method,
      headers: body ? { 'Content-Type': 'application/json' } : {},
      body: body ? JSON.stringify(body) : undefined,
      signal: controller.signal,
    });
    const text = await res.text();
    let json = null;
    try {
      json = text ? JSON.parse(text) : null;
    }
    catch { /* not JSON */ }
    return { status: res.status, ok: res.ok, body: json };
  }
  finally {
    clearTimeout(timer);
  }
}

/**
 * Polls the router's input list. Emits `change` with `{ socket, inputs }` whenever it
 * differs from the last one (and once at first contact), `reachable` with a boolean
 * when the router comes or goes.
 */
export class RouterInputs extends EventEmitter {
  #base;
  #intervalMs;
  #logger;
  #timer = null;
  #last = null;
  #lastJson = null;
  #reachable = null;
  #error = null;

  constructor({ host = '127.0.0.1', apiPort = 8099, intervalMs = POLL_MS, logger = console }) {
    super();
    this.#base = `http://${host}:${apiPort}`;
    this.#intervalMs = intervalMs;
    this.#logger = logger;
  }

  get base() {
    return this.#base;
  }

  /** The last list read, or null before the router first answered. */
  get last() {
    return this.#last;
  }

  /** `{ reachable, error }` of the last poll, for the admin page. */
  get state() {
    return { reachable: this.#reachable === true, error: this.#error, base: this.#base };
  }

  setLogger(logger) {
    this.#logger = logger;
  }

  /**
   * Announce the next list read even if it is unchanged: for a caller whose last attempt to
   * act on it failed (a hand-over the router refused, a cast target that would not start),
   * which would otherwise wait for the router's list to change before trying again.
   */
  invalidate() {
    this.#lastJson = null;
  }

  /** Read the list once; resolves to it, or null when the router did not answer. */
  async poll() {
    let res;
    try {
      res = await call(this.#base, 'GET', '/api/youtube');
    }
    catch (e) {
      this.#note(false, e.name === 'AbortError' ? 'no answer' : e.message);
      return null;
    }
    if (!res.ok || !res.body || !Array.isArray(res.body.inputs)) {
      // An older router has no such route: say what to do about it rather than "404".
      this.#note(false, res.status === 404 ? 'this audio router version has no YouTube Music inputs — update it'
        : `GET /api/youtube answered ${res.status}`);
      return null;
    }
    this.#note(true, null);
    const config = { socket: res.body.socket ?? null, inputs: res.body.inputs };
    const json = JSON.stringify(config);
    if (json !== this.#lastJson) {
      this.#lastJson = json;
      this.#last = config;
      this.emit('change', config);
    }
    return config;
  }

  start() {
    const tick = async () => {
      await this.poll();
      if (this.#timer !== null) {
        this.#timer = setTimeout(tick, this.#intervalMs);
        this.#timer.unref?.();
      }
    };
    this.#timer = setTimeout(tick, 0);
    this.#timer.unref?.();
  }

  stop() {
    clearTimeout(this.#timer);
    this.#timer = null;
  }

  /** `POST /api/youtube/adopt`: the RTP source on `rtpPort` becomes an input. */
  async adopt(rtpPort, maxMinutes) {
    return call(this.#base, 'POST', '/api/youtube/adopt',
      { rtp_port: rtpPort, ...(maxMinutes === null || maxMinutes === undefined ? {} : { max_continuous_play_minutes: maxMinutes }) });
  }

  /** `POST /api/sources`: a new input. */
  async create(label, maxMinutes) {
    return call(this.#base, 'POST', '/api/sources', {
      label,
      kind: 'youtube',
      ...(maxMinutes === null || maxMinutes === undefined ? {} : { youtube: { max_continuous_play_minutes: maxMinutes } }),
    });
  }

  #note(reachable, error) {
    this.#error = error;
    if (reachable !== this.#reachable) {
      this.#reachable = reachable;
      if (reachable) {
        this.#logger.info(`[inputs] the audio router answers at ${this.#base}`);
      }
      else {
        this.#logger.warn(`[inputs] the audio router is not reachable at ${this.#base} (${error}) — retrying every ${this.#intervalMs / 1000} s`);
      }
      this.emit('reachable', reachable);
    }
  }
}

/**
 * Which router input uses which local state and ports, kept in `inputs.json` beside the
 * rest of the add-on's state.
 */
export class InputMap {
  #file;
  #base;
  #entries = {};
  #handedOver = false;

  constructor({ file, base }) {
    this.#file = file;
    this.#base = base;
  }

  /** Whether the file exists — i.e. whether the hand-over has happened. */
  get exists() {
    return fs.existsSync(this.#file);
  }

  get handedOver() {
    return this.#handedOver;
  }

  load() {
    try {
      const saved = JSON.parse(fs.readFileSync(this.#file, 'utf8'));
      this.#entries = saved.inputs && typeof saved.inputs === 'object' ? saved.inputs : {};
      this.#handedOver = saved.handed_over === true;
    }
    catch {
      this.#entries = {};
      this.#handedOver = false;
    }
    return this;
  }

  /** The local stream for router input `id`, allocating one when it is new. */
  streamFor(input, runtimeDir) {
    let e = this.#entries[input.id];
    if (!e) {
      // `main` is the original stream's state root; an input that merely has that id gets its own.
      const local = input.id === 'main' ? 'input-main' : input.id;
      e = { local, dial_port: this.#free('dial_port', DIAL_PORTS), control_port: this.#free('control_port', CONTROL_PORTS) };
      this.#entries[input.id] = e;
      this.save();
    }
    const main = e.local === 'main';
    const name = String(input.label || input.id);
    return {
      id: input.id,
      local: e.local,
      name,
      screenName: `${name} [code]`,
      dialPort: e.dial_port,
      controlPort: e.control_port,
      rtpPort: null,
      sourceId: input.id,
      nodeName: input.node_name,
      maxMinutes: input.max_continuous_play_minutes,
      audioDevice: `pipewire/${input.node_name}`,
      mpvSocket: path.join(runtimeDir, main ? 'ytmusic-mpv.sock' : `ytmusic-mpv-${e.local}.sock`),
      stateDir: main ? this.#base : path.join(this.#base, 'streams', e.local),
      // The original stream keeps the library's own store in the working directory,
      // where its pairing always was (index.js).
      primary: main,
    };
  }

  /** Record an input that takes over an existing local stream (the hand-over). */
  bind(id, local, dialPort, controlPort) {
    this.#entries[id] = { local, dial_port: dialPort, control_port: controlPort };
  }

  /** Forget inputs the router no longer has; their state directories stay on disk. */
  prune(ids) {
    const keep = new Set(ids);
    let changed = false;
    for (const id of Object.keys(this.#entries)) {
      if (!keep.has(id)) {
        delete this.#entries[id];
        changed = true;
      }
    }
    if (changed) {
      this.save();
    }
  }

  markHandedOver() {
    this.#handedOver = true;
    this.save();
  }

  save() {
    fs.mkdirSync(path.dirname(this.#file), { recursive: true });
    const tmp = `${this.#file}.tmp`;
    fs.writeFileSync(tmp, `${JSON.stringify({ handed_over: this.#handedOver, inputs: this.#entries }, null, 2)}\n`);
    fs.renameSync(tmp, this.#file);
  }

  #free(key, pool) {
    const used = new Set(Object.values(this.#entries).map((e) => e[key]));
    const port = pool.find((p) => !used.has(p));
    if (port === undefined) {
      throw new Error(`no free ${key.replace('_', ' ')} left (at most ${pool.length} inputs)`);
    }
    return port;
  }
}

/** A stream's auto-stop as its `settings.json` kept it, or null. */
function savedMinutes(stateDir) {
  try {
    const m = JSON.parse(fs.readFileSync(path.join(stateDir, 'settings.json'), 'utf8')).max_continuous_play_minutes;
    return Number.isInteger(m) ? m : null;
  }
  catch {
    return null;
  }
}

/**
 * Turn the add-on's former streams (`legacy`: as run.sh's streams.py listed them from
 * the old options — `[{ name, rtpPort, dialPort, controlPort }]`, the first one being the
 * original stream) into router inputs, once. Each keeps its local state and ports.
 * Resolves to what happened, one line per stream, for the log and the activity list.
 * Leaves the map un-handed-over when the router could not be reached, so the next
 * start tries again.
 */
export async function handOver({ legacy, map, router, base, logger = console }) {
  const done = [];
  for (const [ i, s ] of legacy.entries()) {
    // streams.py's own id for an extra (it already tells clashing names apart), never `main`.
    const extraId = s.id || streamLocalId(s.name);
    const local = i === 0 ? 'main' : (extraId === 'main' ? 'main-2' : extraId);
    const stateDir = i === 0 ? base : path.join(base, 'streams', local);
    const minutes = savedMinutes(stateDir);
    let res;
    try {
      res = await router.adopt(s.rtpPort, minutes);
      // 404: the router has no source on that port; 409: the one it has is a Bluetooth
      // bridge's. Either way this stream was not there, so it becomes a new input.
      if (res.status === 404 || res.status === 409) {
        res = await router.create(s.name, minutes);
      }
    }
    catch (e) {
      logger.warn(`[inputs] hand-over of "${s.name}" failed (${e.message}) — trying again at the next start`);
      return { ok: false, done };
    }
    const id = res.body?.source?.id ?? res.body?.id;
    if (!res.ok || !id) {
      logger.warn(`[inputs] hand-over of "${s.name}" refused (${res.status}: ${res.body?.message ?? 'no reason'})`);
      return { ok: false, done };
    }
    map.bind(id, local, s.dialPort, s.controlPort);
    done.push(`"${s.name}" → input '${id}' (${res.body?.source ? `adopted RTP port ${s.rtpPort}, ${res.body.moved_links} link(s) kept` : 'created'})`);
  }
  map.markHandedOver();
  for (const line of done) {
    logger.info(`[inputs] handed over ${line}`);
  }
  return { ok: true, done };
}

/** The local id an extra stream's state directory was named by (streams.js `streamId`). */
function streamLocalId(name) {
  const id = String(name ?? '').toLowerCase().normalize('NFKD').replace(/[\u0300-\u036f]/g, '')
    .replace(/[^a-z0-9]+/g, '-')
    .replace(/^-+|-+$/g, '');
  return id || 'stream';
}
