// The admin page's settings endpoint, against a real server on a free port.

import assert from 'node:assert/strict';
import fs from 'node:fs';
import { createServer } from 'node:net';
import os from 'node:os';
import path from 'node:path';
import { after, before, test } from 'node:test';
import startAdmin from '../admin.js';
import PlayLimit from '../playlimit.js';
import Activity from '../activity.js';
import { quietLogger } from './fakes.js';

let server;
let base;
let limit;
let activity;
const repairs = { resets: 0, updates: 0, restarts: 0 };
let level = { level: 80, muted: false };

before(async () => {
  const port = await new Promise((resolve) => {
    const probe = createServer().listen(0, '127.0.0.1', () => {
      const { port: p } = probe.address();
      probe.close(() => resolve(p));
    });
  });
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'admin-'));
  limit = new PlayLimit({ file: path.join(dir, 'settings.json'), logger: quietLogger }).load();
  server = startAdmin({ port, bind: '127.0.0.1', device: { sinkName: 'ytm-out' }, router: { host: '127.0.0.1', apiPort: 1 },
    rtpPort: 46002, jar: { file: path.join(dir, 'cookies.txt') }, probes: { sender: () => null, resolverDaemon: () => false }, playLimit: limit, logger: quietLogger,
    activity: activity = new Activity(),
    maintenance: {
      async resetResolver() { repairs.resets += 1; },
      updater: { available: true, busy: false, lastResult: null, autoUpdateHours: 24,
        async update() { repairs.updates += 1; return { ok: true, before: '2026.08.19', after: '2026.11.23', restarted: true }; } },
      loadedYtdlp: () => '2026.08.19',
      restartAddon: async () => { repairs.restarts += 1; },
    },
    volume: { async get() { return { ...level }; }, async set(v) { level = { ...v }; } } });
  await new Promise((r) => server.once('listening', r));
  base = `http://127.0.0.1:${port}`;
});

after(() => server.close());

const post = (body) => fetch(`${base}/api/settings`, { method: 'POST', headers: { 'Content-Type': 'application/json' },
  body: typeof body === 'string' ? body : JSON.stringify(body) });

test('the maximum continuous play is set through the admin page, and nonsense is refused', async () => {
  const ok = await post({ max_continuous_play_minutes: 120 });
  assert.equal(ok.status, 200);
  assert.equal((await ok.json()).playback_limit.max_minutes, 120);
  assert.equal(limit.maxMinutes, 120);
  const bad = await post({ max_continuous_play_minutes: -5 });
  assert.equal(bad.status, 400);
  assert.match((await bad.json()).error, /whole number of minutes/);
  assert.equal((await post('{')).status, 400);
  assert.equal(limit.maxMinutes, 120, 'a refused value changes nothing');
});

test('behind Home Assistant ingress the same route answers under its prefix', async () => {
  const res = await fetch(`${base}/api/hassio_ingress/abc123/api/settings`, { method: 'POST',
    headers: { 'Content-Type': 'application/json' }, body: JSON.stringify({ max_continuous_play_minutes: 180 }) });
  assert.equal(res.status, 200);
  assert.equal(limit.maxMinutes, 180);
});

test('the activity list is read after the last seq the page has', async () => {
  activity.command('phone', 'Play');
  const second = activity.error('Could not play x', { detail: 'download: HTTP 403 at byte 0' });
  const all = await (await fetch(`${base}/api/activity`)).json();
  assert.deepEqual(all.entries.map((e) => e.text), [ 'Play', 'Could not play x' ]);
  assert.equal(all.last, second);
  const none = await (await fetch(`${base}/api/activity?after=${second}`)).json();
  assert.deepEqual(none.entries, []);
});

test('the repair buttons reach the resolver, the updater and the Supervisor, and say so in the list', async () => {
  assert.equal((await fetch(`${base}/api/resolver/reset`, { method: 'POST' })).status, 200);
  const update = await fetch(`${base}/api/ytdlp/update`, { method: 'POST' });
  assert.equal(update.status, 200);
  assert.equal((await update.json()).after, '2026.11.23');
  assert.equal((await fetch(`${base}/api/restart`, { method: 'POST' })).status, 202);
  await new Promise((r) => setTimeout(r, 300)); // the restart is answered first, then run
  assert.deepEqual(repairs, { resets: 1, updates: 1, restarts: 1 });
  const texts = activity.since(0).entries.filter((e) => e.source === 'admin page').map((e) => e.text);
  assert.deepEqual(texts, [ 'Reset the resolver', 'Update yt-dlp', 'Restart the add-on' ]);
});

test('the volume is shown in the status and set from the page, and nonsense is refused', async () => {
  const status = await (await fetch(`${base}/api/status`)).json();
  assert.deepEqual(status.receiver.volume, { level: 80, muted: false });
  const set = (body) => fetch(`${base}/api/volume`, { method: 'POST', headers: { 'Content-Type': 'application/json' },
    body: JSON.stringify(body) });
  const ok = await set({ level: 45 });
  assert.equal(ok.status, 200);
  assert.deepEqual((await ok.json()).volume, { level: 45, muted: false });
  assert.equal((await set({ muted: true })).status, 200);
  assert.deepEqual(level, { level: 45, muted: true }, 'mute alone keeps the level');
  assert.equal((await set({ level: 140 })).status, 400);
  assert.equal((await set({ level: 'loud' })).status, 400);
  assert.deepEqual(level, { level: 45, muted: true });
});
