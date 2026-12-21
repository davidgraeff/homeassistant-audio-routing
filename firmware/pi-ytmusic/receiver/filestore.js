/**
 * A yt-cast-receiver data store in one JSON file.
 *
 * The library keeps its Lounge screens (the ids and tokens a phone paired with) in a
 * data store, by default node-persist under the working directory. With several
 * streams in one process that would be one store for all of them, and each would load
 * the other's screens. The primary stream keeps the default store, so its pairing
 * survives; every other stream gets one of these in its own directory.
 *
 * The library calls `setLogger`, `get`, `set` and `clear`, and nothing else.
 */

import { mkdir, readFile, rename, writeFile } from 'fs/promises';
import path from 'path';

export default class FileDataStore {
  #file;
  #data = null;
  #writing = Promise.resolve();
  logger = console;

  constructor(file) {
    this.#file = file;
  }

  setLogger(logger) {
    this.logger = logger;
  }

  async #load() {
    if (this.#data) {
      return this.#data;
    }
    try {
      this.#data = JSON.parse(await readFile(this.#file, 'utf8'));
    }
    catch (e) {
      if (e.code !== 'ENOENT') {
        this.logger.warn(`[filestore] ${this.#file} is unreadable (${e.message}) — starting empty`);
      }
      this.#data = {};
    }
    return this.#data;
  }

  /** Written through a temporary file and a rename, so a crash never leaves half a file. */
  #save() {
    const text = JSON.stringify(this.#data);
    this.#writing = this.#writing.then(async () => {
      await mkdir(path.dirname(this.#file), { recursive: true });
      const tmp = `${this.#file}.tmp`;
      await writeFile(tmp, text, { mode: 0o600 });
      await rename(tmp, this.#file);
    }).catch((e) => this.logger.error(`[filestore] cannot write ${this.#file}: ${e.message}`));
    return this.#writing;
  }

  async get(key) {
    return (await this.#load())[key] ?? null;
  }

  async set(key, value) {
    (await this.#load())[key] = value;
    await this.#save();
  }

  async clear() {
    this.#data = {};
    await this.#save();
  }
}
