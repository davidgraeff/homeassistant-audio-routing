// Several streams in one receiver: the stream list, their separate Lounge stores, the
// activity log they share, and an admin page that answers for each.

import assert from 'node:assert/strict';
import fs from 'node:fs';
import { createServer } from 'node:net';
import os from 'node:os';
import path from 'node:path';
import { after, before, test } from 'node:test';
import startAdmin from '../admin.js';
import Activity from '../activity.js';
import FileDataStore from '../filestore.js';
import PlayLimit from '../playlimit.js';
import { streamId, streamsFromEnv } from '../streams.js';
import { validateExtraStreams } from '../streamconfig.js';
import { quietLogger } from './fakes.js';

const two = [
  { name: 'Musik (Home Assistant)', sink: 'ytm-out', rtpPort: 46002, dialPort: 8098, controlPort: 8094 },
  { id: 'kuche', name: 'Küche', sink: 'ytm-out-kuche', rtpPort: 46003, dialPort: 8111, controlPort: 8131 },
];

test('without YTCR_STREAMS there is the one stream the variables always described', () => {
  const [ s, ...rest ] = streamsFromEnv({ YTCR_DEVICE_NAME: 'Musik', YTCR_DIAL_PORT: '8098', YTCR_RTP_PORT: '46002',
    YTCR_CONTROL_PORT: '8094', XDG_RUNTIME_DIR: '/run/pw' }, 'host');
  assert.equal(rest.length, 0);
  assert.equal(s.id, 'main');
  assert.equal(s.primary, true);
  assert.equal(s.dialPort, 8098);
  assert.equal(s.audioDevice, 'pipewire/ytm-out');
  assert.equal(s.mpvSocket, '/run/pw/ytmusic-mpv.sock');
});

test('the first listed stream keeps the original state; the others get their own', () => {
  const [ first, second ] = streamsFromEnv({ YTCR_STREAMS: JSON.stringify(two), YTCR_STATE_DIR: '/data/state',
    XDG_RUNTIME_DIR: '/run/pw' });
  assert.equal(first.id, 'main');
  assert.equal(first.stateDir, '/data/state');
  assert.equal(first.mpvSocket, '/run/pw/ytmusic-mpv.sock');
  assert.equal(second.id, 'kuche');
  assert.equal(second.primary, false);
  assert.equal(second.stateDir, path.join('/data/state', 'streams', 'kuche'));
  assert.equal(second.audioDevice, 'pipewire/ytm-out-kuche');
  assert.equal(second.mpvSocket, '/run/pw/ytmusic-mpv-kuche.sock');
});

test('two streams on one port or one sink are refused, so two casts never share one', () => {
  const clash = [ two[0], { ...two[1], rtpPort: 46002 } ];
  assert.throws(() => streamsFromEnv({ YTCR_STREAMS: JSON.stringify(clash) }), /same RTP port/);
  const dial = [ two[0], { ...two[1], dialPort: 8098 } ];
  assert.throws(() => streamsFromEnv({ YTCR_STREAMS: JSON.stringify(dial) }), /same DIAL port/);
  assert.throws(() => streamsFromEnv({ YTCR_STREAMS: '[]' }), /at least one/);
  assert.throws(() => streamsFromEnv({ YTCR_STREAMS: '{' }), /not JSON/);
});

test('a stream id is the name without accents or punctuation, like run.sh makes it', () => {
  assert.equal(streamId('Küche'), 'kuche');
  assert.equal(streamId('Wohnzimmer (oben)'), 'wohnzimmer-oben');
  assert.equal(streamId('!!!'), 'stream');
});

test('a stream\'s Lounge store survives a restart in its own file', async () => {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'filestore-'));
  const file = path.join(dir, 'streams', 'kuche', 'lounge.json');
  const store = new FileDataStore(file);
  store.setLogger(quietLogger);
  assert.equal(await store.get('yt-cast-receiver.mdxContext'), null);
  await store.set('yt-cast-receiver.mdxContext', { screenId: 'abc' });
  const again = new FileDataStore(file);
  assert.deepEqual(await again.get('yt-cast-receiver.mdxContext'), { screenId: 'abc' });
  await again.clear();
  assert.equal(await new FileDataStore(file).get('yt-cast-receiver.mdxContext'), null);
});

test('one activity log for all streams, each entry saying which stream it is about', () => {
  const log = new Activity();
  const kitchen = log.forStream('kuche');
  log.ok('yt-dlp updated');
  kitchen.command('phone', 'Volume 50%', { coalesce: 'vol' });
  log.forStream('main').command('phone', 'Volume 40%', { coalesce: 'vol' });
  kitchen.command('phone', 'Volume 55%', { coalesce: 'vol' });
  const entries = kitchen.since(0).entries;
  assert.deepEqual(entries.map((e) => [ e.stream, e.text ]), [
    [ null, 'yt-dlp updated' ],
    [ 'kuche', 'Volume 50%' ],
    [ 'main', 'Volume 40%' ],
    [ 'kuche', 'Volume 55%' ],
  ], 'a burst is only merged within one stream');
});

test('the page\'s stream list is checked like run.sh would, so every saved stream starts', () => {
  const primary = { name: 'Musik (Home Assistant)', rtpPort: 46002 };
  assert.deepEqual(validateExtraStreams([ { name: ' Küche ', rtp_port: '' }, { name: 'Bad', rtp_port: 46010 } ], primary),
    { ok: true, streams: [ { name: 'Küche' }, { name: 'Bad', rtp_port: 46010 } ] });
  const refused = (list) => validateExtraStreams(list, primary).error;
  assert.match(refused([ { name: '' } ]), /no name/);
  assert.match(refused([ { name: 'musik (home assistant)' } ]), /used twice/);
  assert.match(refused([ { name: 'Bad' }, { name: 'BAD!' } ]), /used twice|too close/);
  assert.match(refused([ { name: 'Main' } ]), /too close/);
  assert.match(refused([ { name: 'Bad', rtp_port: 46002 } ]), /already used/);
  assert.match(refused([ { name: 'Bad', rtp_port: 80 } ]), /1024 to 65535/);
  assert.match(refused(Array.from({ length: 9 }, (_, i) => ({ name: `S${i}` }))), /at most 8/);
  assert.match(refused('nope'), /list/);
});

let server;
let base;
const options = { extra: [ { name: 'Küche' } ], saved: null, restarts: 0 };
const levels = { main: { level: 80, muted: false }, kuche: { level: 30, muted: false } };
let log;

before(async () => {
  const port = await new Promise((resolve) => {
    const probe = createServer().listen(0, '127.0.0.1', () => {
      const { port: p } = probe.address();
      probe.close(() => resolve(p));
    });
  });
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'admin-streams-'));
  log = new Activity();
  const stream = (id, name, rtpPort) => ({
    id,
    device: { name, screenName: `${name} [code]`, dialPort: 1, sinkName: `ytm-out-${id}` },
    rtpPort,
    probes: { sender: () => null },
    playLimit: new PlayLimit({ file: path.join(dir, id, 'settings.json'), logger: quietLogger }).load(),
    activity: log.forStream(id),
    volume: { async get() { return { ...levels[id] }; }, async set(v) { levels[id] = { ...v }; } },
  });
  server = startAdmin({ port, bind: '127.0.0.1', router: { host: '127.0.0.1', apiPort: 1 },
    jar: { file: path.join(dir, 'cookies.txt') }, resolverDaemon: () => false, activity: log, logger: quietLogger,
    maintenance: { async restartAddon() { options.restarts += 1; } },
    streamOptions: {
      available: true,
      async extraStreams() { return options.extra; },
      async setExtraStreams(list) { options.saved = list; options.extra = list; },
    },
    streams: [ stream('main', 'Musik', 46002), stream('kuche', 'Küche', 46003) ] });
  await new Promise((r) => server.once('listening', r));
  base = `http://127.0.0.1:${port}`;
});

after(() => server.close());

test('the admin page answers for the stream a request names, and lists them all', async () => {
  const first = await (await fetch(`${base}/api/status`)).json();
  assert.equal(first.stream, 'main');
  assert.deepEqual(first.streams, [ { id: 'main', name: 'Musik', rtp_port: 46002, dial_port: 1 },
    { id: 'kuche', name: 'Küche', rtp_port: 46003, dial_port: 1 } ]);
  assert.equal(first.rtp.port, 46002);
  assert.equal(first.receiver.volume.level, 80);
  const kitchen = await (await fetch(`${base}/api/status?stream=kuche`)).json();
  assert.equal(kitchen.stream, 'kuche');
  assert.equal(kitchen.receiver.device_name, 'Küche');
  assert.equal(kitchen.rtp.port, 46003);
  assert.equal(kitchen.receiver.volume.level, 30);
  const unknown = await (await fetch(`${base}/api/status?stream=nope`)).json();
  assert.equal(unknown.stream, 'main', 'an unknown stream falls back to the first');
});

test('a volume change reaches only the stream it names, and says so in the list', async () => {
  const res = await fetch(`${base}/api/volume?stream=kuche`, { method: 'POST',
    headers: { 'Content-Type': 'application/json' }, body: JSON.stringify({ level: 45 }) });
  assert.equal(res.status, 200);
  assert.equal(levels.kuche.level, 45);
  assert.equal(levels.main.level, 80);
  const { entries } = await (await fetch(`${base}/api/activity`)).json();
  assert.equal(entries.at(-1).stream, 'kuche');
  assert.equal(entries.at(-1).text, 'Volume 45%');
});

test('each stream keeps its own auto-stop', async () => {
  const res = await fetch(`${base}/api/settings?stream=kuche`, { method: 'POST',
    headers: { 'Content-Type': 'application/json' }, body: JSON.stringify({ max_continuous_play_minutes: 60 }) });
  assert.equal(res.status, 200);
  const kitchen = await (await fetch(`${base}/api/status?stream=kuche`)).json();
  const first = await (await fetch(`${base}/api/status`)).json();
  assert.equal(kitchen.playback_limit.max_minutes, 60);
  assert.notEqual(first.playback_limit.max_minutes, 60);
});

test('the page reads the extra streams from the add-on options, and saving restarts the add-on', async () => {
  const before = await (await fetch(`${base}/api/streams`)).json();
  assert.equal(before.editable, true);
  assert.deepEqual(before.primary, { name: 'Musik', rtp_port: 46002 });
  assert.deepEqual(before.extra, [ { name: 'Küche' } ]);
  assert.deepEqual(before.running.map((r) => r.id), [ 'main', 'kuche' ]);

  const put = (extra) => fetch(`${base}/api/streams`, { method: 'PUT', headers: { 'Content-Type': 'application/json' },
    body: JSON.stringify({ extra_streams: extra }) });
  const bad = await put([ { name: 'Musik' } ]);
  assert.equal(bad.status, 400);
  assert.match((await bad.json()).error, /used twice/);
  assert.equal(options.saved, null, 'a refused list is not saved');

  const ok = await put([ { name: 'Bad', rtp_port: 46010 } ]);
  assert.equal(ok.status, 202);
  assert.deepEqual(options.saved, [ { name: 'Bad', rtp_port: 46010 } ]);
  await new Promise((r) => setTimeout(r, 400));
  assert.equal(options.restarts, 1);
  const { entries } = await (await fetch(`${base}/api/activity`)).json();
  assert.match(entries.at(-1).text, /Streams changed/);
});
