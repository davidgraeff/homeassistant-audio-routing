/**
 * Keeps the yt-dlp the resolver runs current: on request from the admin page, once a
 * day if configured, and once shortly after start.
 *
 * Why the receiver does this itself. YouTube changes its player every few weeks and an
 * old yt-dlp then resolves nothing (observed 2026-12-05: yt-dlp 2026.08.19 failed every
 * client on player 05692067, 2026.11.23 resolved). `run.sh` upgrades at boot, but this
 * process runs for weeks, and the boot upgrade finishes *after* the long-lived daemon has
 * imported the old version (2 s after, on the add-on) — so even a restart kept the old
 * one until the next. Installing is not enough either way: the daemon only picks a new
 * version up when it is restarted, which is the second half of every path here.
 */

import { execFile } from 'child_process';

/** pip resolving and installing four packages: seconds on x86, minutes on a Pi. */
const PIP_TIMEOUT_MS = 10 * 60 * 1000;
/** `yt-dlp --version` imports the whole extractor set. */
const VERSION_TIMEOUT_MS = 30 * 1000;
/** After start, when to check that the daemon runs the installed version (the boot race). */
const FIRST_CHECK_MS = 90 * 1000;
/** What run.sh installs, so the two can never upgrade different sets. */
export const DEFAULT_PACKAGES = [ 'yt-dlp', 'yt-dlp-ejs', 'yt-dlp-remote-cipher', 'bgutil-ytdlp-pot-provider' ];

function run(file, args, timeout) {
  return new Promise((resolve) => {
    execFile(file, args, { timeout, encoding: 'utf8', maxBuffer: 4 * 1024 * 1024 }, (error, stdout, stderr) => {
      resolve({ ok: !error, stdout: stdout ?? '', stderr: stderr ?? '', error: error?.message ?? null });
    });
  });
}

/** The last few lines of a command's output, for a person to read. */
function tail(text, lines = 6) {
  return text.trim().split('\n').slice(-lines).join('\n');
}

export default class YtdlpUpdater {
  #python;
  #ytdlp;
  #packages;
  #daemon;
  #activity;
  #logger;
  #autoUpdateMs;
  #running = null;
  #lastResult = null;
  #timers = [];

  /**
   * @param {object} o
   * @param {string} o.python        The venv's python, whose `-m pip` installs into the venv.
   * @param {string} o.ytdlp         The venv's yt-dlp, for the installed version.
   * @param {() => object|null} o.daemon  The long-lived yt-dlp (ytdlp.js), if there is one.
   * @param {number} [o.autoUpdateHours]  0 = only on request.
   */
  constructor({ python, ytdlp, daemon = () => null, packages = DEFAULT_PACKAGES, activity = null,
    autoUpdateHours = 0, logger = console }) {
    this.#python = python;
    this.#ytdlp = ytdlp;
    this.#daemon = daemon;
    this.#packages = packages;
    this.#activity = activity;
    this.#autoUpdateMs = autoUpdateHours > 0 ? autoUpdateHours * 3600 * 1000 : 0;
    this.#logger = logger;
  }

  setLogger(logger) {
    this.#logger = logger;
  }

  /** Whether updating is possible here at all (a venv is known). */
  get available() {
    return !!this.#python && !!this.#ytdlp;
  }

  /** Whether an update is running right now. */
  get busy() {
    return !!this.#running;
  }

  /** The outcome of the last update, for the admin page; null before the first. */
  get lastResult() {
    return this.#lastResult;
  }

  get autoUpdateHours() {
    return this.#autoUpdateMs / 3600 / 1000;
  }

  /** The version installed in the venv, or null when it cannot be run. */
  async installedVersion() {
    if (!this.#ytdlp) {
      return null;
    }
    const r = await run(this.#ytdlp, [ '--version' ], VERSION_TIMEOUT_MS);
    return r.ok ? r.stdout.trim() : null;
  }

  /** Start the post-boot check and, if configured, the daily update. */
  start() {
    if (!this.available) {
      return;
    }
    const first = setTimeout(() => void this.syncDaemon('the installed yt-dlp is newer than the one it loaded'),
      FIRST_CHECK_MS);
    first.unref?.();
    this.#timers.push(first);
    if (this.#autoUpdateMs) {
      const every = setInterval(() => void this.update({ automatic: true }), this.#autoUpdateMs);
      every.unref?.();
      this.#timers.push(every);
    }
  }

  stop() {
    for (const t of this.#timers) {
      clearTimeout(t);
      clearInterval(t);
    }
    this.#timers = [];
  }

  /**
   * Restart the daemon if it runs a different version than the one installed. Returns
   * whether it did.
   */
  async syncDaemon(reason) {
    const daemon = this.#daemon();
    if (!daemon?.version) {
      return false;
    }
    const installed = await this.installedVersion();
    if (!installed || installed === daemon.version) {
      return false;
    }
    this.#logger.info(`[ytdlp-update] the resolver runs yt-dlp ${daemon.version}, ${installed} is installed — restarting it`);
    this.#activity?.info(`Restarting the resolver to load yt-dlp ${installed}`, { detail: `it was running ${daemon.version}: ${reason}` });
    return daemon.restart(`yt-dlp ${installed} is installed (was running ${daemon.version})`);
  }

  /**
   * Upgrade yt-dlp and its plugins, then restart the daemon if the version changed.
   * One at a time: a second request while one runs gets the running one's answer.
   *
   * Resolves `{ ok, before, after, restarted, output }`; never rejects.
   */
  update({ automatic = false } = {}) {
    if (!this.available) {
      return Promise.resolve({ ok: false, error: 'no yt-dlp venv is configured here' });
    }
    if (!this.#running) {
      this.#running = this.#update(automatic).finally(() => {
        this.#running = null;
      });
    }
    return this.#running;
  }

  async #update(automatic) {
    const started = Date.now();
    const before = await this.installedVersion();
    this.#logger.info(`[ytdlp-update] ${automatic ? 'daily update' : 'update requested'}: yt-dlp ${before ?? 'unknown'}`);
    const r = await run(this.#python, [ '-m', 'pip', 'install', '--quiet', '--disable-pip-version-check',
      '--upgrade', ...this.#packages ], PIP_TIMEOUT_MS);
    const after = await this.installedVersion();
    const seconds = Math.round((Date.now() - started) / 1000);
    let result;
    if (!r.ok) {
      result = { ok: false, before, after, restarted: false, error: r.error, output: tail(r.stderr || r.stdout) };
      this.#logger.warn(`[ytdlp-update] pip failed after ${seconds}s: ${r.error}`);
      this.#activity?.error('yt-dlp update failed', { detail: result.output || r.error });
    }
    else {
      const daemon = this.#daemon();
      // Compared with what the daemon runs, not only with `before`: an earlier upgrade
      // (the boot one) may have installed a version the daemon never loaded.
      const restarted = !!daemon && !!after && daemon.version !== after
        ? daemon.restart(`yt-dlp updated to ${after}`) : false;
      result = { ok: true, before, after, restarted, output: tail(r.stdout) };
      const changed = before !== after;
      this.#logger.info(`[ytdlp-update] ${changed ? `updated ${before} -> ${after}` : `already current (${after})`}`
        + ` in ${seconds}s${restarted ? ', resolver restarted' : ''}`);
      if (changed || restarted || !automatic) {
        this.#activity?.ok(changed ? `yt-dlp updated: ${before} → ${after}` : `yt-dlp is current (${after})`,
          { detail: restarted ? 'the resolver was restarted to load it' : null });
      }
    }
    this.#lastResult = { ...result, at: Date.now(), automatic };
    return result;
  }
}
