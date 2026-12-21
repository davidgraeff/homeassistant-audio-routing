/**
 * Watches the audio router's PipeWire socket, so the players can be restarted when the
 * router's PipeWire comes back.
 *
 * Each input's mpv plays straight into the router's graph through this socket. When the
 * router restarts (an update, a deploy), its PipeWire goes away and a new one binds a
 * new socket at the same path. An mpv that was connected never reconnects by itself —
 * measured 2026-12-21: after the server came back it failed every song with "Host is
 * down", while a freshly started mpv played at once. Meanwhile `--audio-fallback-to-null`
 * keeps the song going silently instead of failing it, so nothing is skipped.
 *
 * So this polls the socket's identity (device, inode and change time — a deleted file's
 * inode number is often reused at once). A socket that was gone and is there again, or
 * one that is not the one seen before — the router's PipeWire restarted — calls
 * `onReturn`, which restarts the players and puts back what they were playing
 * (`MpvPlayer.reattach`). A socket that is gone is only noted: there is nothing to
 * reconnect to yet.
 */

import fs from 'fs';

export const WATCH_MS = 1000;

function identity(file) {
  try {
    const st = fs.statSync(file);
    return `${st.dev}:${st.ino}:${st.ctimeMs}`;
  }
  catch {
    return null;
  }
}

/**
 * Start watching `socket`. `onReturn()` runs when a socket appears that is not the one
 * seen before (never for the first one found), `onLoss()` when it disappears. Returns
 * `{ stop(), present }`.
 */
export function watchRouterSocket(socket, { onReturn, onLoss = () => {}, intervalMs = WATCH_MS, logger = console } = {}) {
  let seen = identity(socket);
  let present = seen !== null;
  if (!present) {
    logger.warn(`[audio] the audio router's PipeWire socket ${socket} is not there yet — songs play silently until it is`);
  }
  const timer = setInterval(() => {
    const now = identity(socket);
    if (now === null) {
      if (present) {
        present = false;
        logger.warn(`[audio] the audio router's PipeWire went away (${socket})`);
        onLoss();
      }
      return;
    }
    if (now !== seen || !present) {
      const first = !watcher.everSeen;
      seen = now;
      present = true;
      watcher.everSeen = true;
      logger.info(`[audio] the audio router's PipeWire is ${first ? 'there' : 'back'} — ${first ? 'connecting the players' : 'restarting the players'}`);
      onReturn({ first });
      return;
    }
    present = true;
  }, intervalMs);
  timer.unref?.();
  const watcher = {
    everSeen: seen !== null,
    get present() {
      return present;
    },
    stop() {
      clearInterval(timer);
    },
  };
  return watcher;
}
