/**
 * What the receiver's Lounge screen says about itself, overridable from a file.
 *
 * yt-cast-receiver binds every screen with fixed `capabilities` (`dsp,mic,dpa,ntb`) and a
 * fixed `deviceInfo` (`Generic SmartTV`, os `Windows 10.0`, year 0); only brand and model
 * are options. A phone decides parts of its UI from what a screen reports — the YouTube
 * Music app shows no volume slider for this receiver although every `onVolumeChanged`
 * arrives — so these are the values to try. `screen.json` in the state directory, e.g.
 *
 *   { "deviceInfo": { "os": "Android", "osVersion": "12", "year": 2023 },
 *     "capabilities": "dsp,mic,dpa,ntb,vsp" }
 *
 * is merged into every bind from the next start on. No file, no change. The library
 * exports neither BindParams nor its defaults, so `toQueryString` is wrapped on the class,
 * imported from the file the library itself uses.
 */

import { readFile } from 'fs/promises';
import path from 'path';
import { fileURLToPath, pathToFileURL } from 'url';

/** Read `file`; null when it does not exist. Throws on a file that is not a JSON object. */
export async function readScreenIdentity(file) {
  let text;
  try {
    text = await readFile(file, 'utf8');
  }
  catch (e) {
    if (e.code === 'ENOENT') {
      return null;
    }
    throw e;
  }
  const o = JSON.parse(text);
  if (!o || typeof o !== 'object' || Array.isArray(o)) {
    throw new Error('expected a JSON object');
  }
  return {
    deviceInfo: o.deviceInfo && typeof o.deviceInfo === 'object' ? o.deviceInfo : null,
    capabilities: typeof o.capabilities === 'string' ? o.capabilities : null,
    app: typeof o.app === 'string' ? o.app : null,
  };
}

/** Apply an identity to one BindParams-like object, in place. */
export function applyIdentity(params, identity) {
  if (identity.deviceInfo) {
    params.deviceInfo = { ...params.deviceInfo, ...identity.deviceInfo };
  }
  if (identity.capabilities) {
    params.capabilities = identity.capabilities;
  }
  if (identity.app) {
    params.app = identity.app;
  }
}

/** Wrap BindParams once with the identity in `file`. Returns the identity applied, or null. */
export async function overrideScreenIdentity(file, { logger = console } = {}) {
  let identity;
  try {
    identity = await readScreenIdentity(file);
  }
  catch (e) {
    logger.warn(`[screen] ignoring ${file}: ${e.message}`);
    return null;
  }
  if (!identity) {
    return null;
  }
  let BindParams;
  try {
    const dist = path.dirname(fileURLToPath(import.meta.resolve('yt-cast-receiver')));
    ({ default: BindParams } = await import(pathToFileURL(path.join(dist, 'lib', 'app', 'BindParams.js')).href));
  }
  catch (e) {
    logger.warn(`[screen] cannot reach yt-cast-receiver's BindParams (${e.message}) — ${file} not applied`);
    return null;
  }
  const original = BindParams?.prototype?.toQueryString;
  if (typeof original !== 'function') {
    logger.warn(`[screen] yt-cast-receiver's BindParams has no toQueryString — ${file} not applied`);
    return null;
  }
  BindParams.prototype.toQueryString = function (...args) {
    applyIdentity(this, identity);
    return original.apply(this, args);
  };
  logger.info(`[screen] binding with ${JSON.stringify(identity)} from ${file}`);
  return identity;
}
