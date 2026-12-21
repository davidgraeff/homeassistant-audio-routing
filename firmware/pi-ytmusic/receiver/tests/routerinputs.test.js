/**
 * The add-on's side of the audio router's YouTube Music inputs: reading the list, the
 * local state per input, the one-time hand-over of the old streams, and noticing that
 * the router's PipeWire came back.
 */

import assert from 'node:assert/strict';
import fs from 'node:fs';
import { createServer } from 'node:http';
import os from 'node:os';
import path from 'node:path';
import { test } from 'node:test';
import { CONTROL_PORTS, DIAL_PORTS, InputMap, RouterInputs, handOver } from '../routerinputs.js';
import { watchRouterSocket } from '../routeraudio.js';
import { quietLogger } from './fakes.js';

const tmp = () => fs.mkdtempSync(path.join(os.tmpdir(), 'router-inputs-'));
const input = (id, label = id) => ({ id, label, node_name: `youtube-in-${id}`, max_continuous_play_minutes: 180 });

test('a new input gets its own state and the next free ports, kept across a restart', () => {
  const base = tmp();
  const file = path.join(base, 'inputs.json');
  const map = new InputMap({ file, base }).load();
  const a = map.streamFor(input('kitchen', 'Küche'), '/run/x');
  assert.equal(a.name, 'Küche');
  assert.equal(a.sourceId, 'kitchen');
  assert.equal(a.audioDevice, 'pipewire/youtube-in-kitchen');
  assert.equal(a.stateDir, path.join(base, 'streams', 'kitchen'));
  assert.equal(a.primary, false);
  assert.equal(a.rtpPort, null);
  assert.deepEqual([ a.dialPort, a.controlPort ], [ DIAL_PORTS[0], CONTROL_PORTS[0] ]);
  const b = map.streamFor(input('bath'), '/run/x');
  assert.deepEqual([ b.dialPort, b.controlPort ], [ DIAL_PORTS[1], CONTROL_PORTS[1] ]);
  const again = new InputMap({ file, base }).load().streamFor(input('bath'), '/run/x');
  assert.deepEqual([ again.dialPort, again.controlPort ], [ b.dialPort, b.controlPort ]);
  // A removed input frees its ports for the next one.
  map.prune([ 'bath' ]);
  assert.equal(map.streamFor(input('office'), '/run/x').dialPort, DIAL_PORTS[0]);
});

test('the old streams are handed over once: adopted where the router had them, created where not', async () => {
  const base = tmp();
  fs.mkdirSync(path.join(base, 'streams', 'kuche'), { recursive: true });
  fs.writeFileSync(path.join(base, 'settings.json'), JSON.stringify({ max_continuous_play_minutes: 90 }));
  const calls = [];
  const router = {
    async adopt(port, minutes) {
      calls.push([ 'adopt', port, minutes ]);
      return port === 46002
        ? { ok: true, status: 200, body: { source: { id: 'youtube-music' }, moved_links: 2 } }
        : { ok: false, status: 404, body: { message: 'no RTP source' } };
    },
    async create(label, minutes) {
      calls.push([ 'create', label, minutes ]);
      return { ok: true, status: 201, body: { id: 'k-che' } };
    },
  };
  const map = new InputMap({ file: path.join(base, 'inputs.json'), base }).load();
  const legacy = [
    { name: 'Musik (Home Assistant)', rtpPort: 46002, dialPort: 8098, controlPort: 8094 },
    { name: 'Küche', rtpPort: 46003, dialPort: 8111, controlPort: 8131 },
  ];
  const result = await handOver({ legacy, map, router, base, logger: quietLogger });
  assert.equal(result.ok, true);
  assert.deepEqual(calls, [ [ 'adopt', 46002, 90 ], [ 'adopt', 46003, null ], [ 'create', 'Küche', null ] ]);
  assert.equal(map.handedOver, true);
  // The original stream keeps its state root, so the phone still knows it.
  const main = map.streamFor(input('youtube-music', 'YouTube Music'), '/run/x');
  assert.deepEqual([ main.primary, main.stateDir, main.dialPort, main.controlPort ], [ true, base, 8098, 8094 ]);
  const kitchen = map.streamFor(input('k-che', 'Küche'), '/run/x');
  assert.deepEqual([ kitchen.stateDir, kitchen.dialPort ], [ path.join(base, 'streams', 'kuche'), 8111 ]);
  assert.equal(new InputMap({ file: path.join(base, 'inputs.json'), base }).load().handedOver, true);
});

test('a hand-over the router could not take is tried again at the next start', async () => {
  const base = tmp();
  const map = new InputMap({ file: path.join(base, 'inputs.json'), base }).load();
  const router = { async adopt() { throw new Error('connection refused'); }, async create() { throw new Error('no'); } };
  const result = await handOver({ legacy: [ { name: 'Musik', rtpPort: 46002, dialPort: 8098, controlPort: 8094 } ],
    map, router, base, logger: quietLogger });
  assert.equal(result.ok, false);
  assert.equal(map.handedOver, false);
  assert.equal(map.exists, false);
});

test('the list is read from the router, and only a change is announced', async () => {
  let body = { socket: '/share/pipewire-audio-router/pipewire-0', inputs: [ input('kitchen') ] };
  let status = 200;
  const server = createServer((req, res) => {
    assert.equal(req.url, '/api/youtube');
    res.writeHead(status, { 'Content-Type': 'application/json' });
    res.end(JSON.stringify(status === 200 ? body : { message: 'nope' }));
  });
  await new Promise((r) => server.listen(0, '127.0.0.1', r));
  const inputs = new RouterInputs({ host: '127.0.0.1', apiPort: server.address().port, logger: quietLogger });
  const changes = [];
  inputs.on('change', (c) => changes.push(c.inputs.map((i) => i.id)));
  await inputs.poll();
  await inputs.poll();
  assert.deepEqual(changes, [ [ 'kitchen' ] ]);
  body = { ...body, inputs: [ input('kitchen'), input('bath') ] };
  await inputs.poll();
  assert.deepEqual(changes, [ [ 'kitchen' ], [ 'kitchen', 'bath' ] ]);
  assert.equal(inputs.state.reachable, true);
  status = 404;
  assert.equal(await inputs.poll(), null);
  assert.equal(inputs.state.reachable, false);
  assert.match(inputs.state.error, /update it/);
  assert.equal(inputs.last.inputs.length, 2, 'the last list stays while the router is away');
  server.close();
});

test('the players are restarted when the router\'s PipeWire is back, not when it first is there', async () => {
  const dir = tmp();
  const socket = path.join(dir, 'pipewire-0');
  fs.writeFileSync(socket, '');
  const events = [];
  const watcher = watchRouterSocket(socket, {
    intervalMs: 10,
    logger: quietLogger,
    onReturn: () => events.push('back'),
    onLoss: () => events.push('gone'),
  });
  const wait = (ms) => new Promise((r) => { setTimeout(r, ms); });
  await wait(40);
  assert.deepEqual(events, [], 'the socket that was there from the start is not news');
  fs.unlinkSync(socket);
  await wait(40);
  fs.writeFileSync(socket, ''); // a new file: a new inode, like a restarted PipeWire's socket
  await wait(40);
  assert.deepEqual(events, [ 'gone', 'back' ]);
  watcher.stop();
});

test('the admin page follows the router\'s inputs, and leaves their auto-stop to the router', async () => {
  const { default: startAdmin } = await import('../admin.js');
  const { default: PlayLimit } = await import('../playlimit.js');
  const dir = tmp();
  const socket = path.join(dir, 'pipewire-0');
  fs.writeFileSync(socket, '');
  const running = [];
  const inputs = {
    state: { reachable: true, error: null, base: 'http://127.0.0.1:8099' },
    last: { socket, inputs: [ input('kitchen', 'Küche') ] },
  };
  const probe = await new Promise((resolve) => {
    const s = createServer().listen(0, '127.0.0.1', () => {
      const { port } = s.address();
      s.close(() => resolve(port));
    });
  });
  const server = startAdmin({ port: probe, bind: '127.0.0.1', router: { host: '127.0.0.1', apiPort: 1 },
    jar: { file: path.join(dir, 'cookies.txt') }, resolverDaemon: () => false, logger: quietLogger,
    streams: () => running, inputs });
  await new Promise((r) => server.once('listening', r));
  const base = `http://127.0.0.1:${probe}`;
  try {
    // Before the first input runs: an answer, not a crash.
    let s = await (await fetch(`${base}/api/status`)).json();
    assert.equal(s.mode, 'router');
    assert.equal(s.stream, null);
    assert.equal(s.inputs.socket_present, true);
    assert.deepEqual(s.inputs.listed.map((i) => i.label), [ 'Küche' ]);

    running.push({
      id: 'kitchen',
      device: { name: 'Küche', screenName: 'Küche [code]', dialPort: 8098, sinkName: 'youtube-in-kitchen' },
      rtpPort: null,
      sourceId: 'kitchen',
      probes: { sender: () => null },
      playLimit: new PlayLimit({ file: path.join(dir, 'settings.json'), logger: quietLogger }).load(),
      volume: { async get() { return { level: 100, muted: false }; }, async set() {} },
    });
    s = await (await fetch(`${base}/api/status`)).json();
    assert.equal(s.stream, 'kitchen');
    assert.equal(s.rtp, null);
    assert.equal(s.receiver.sink_present, true);
    assert.equal(s.receiver.source_id, 'kitchen');
    assert.equal(s.playback_limit.set_in_router, true);
    const set = await fetch(`${base}/api/settings`, { method: 'POST', headers: { 'Content-Type': 'application/json' },
      body: JSON.stringify({ max_continuous_play_minutes: 30 }) });
    assert.equal(set.status, 409);
    assert.equal((await fetch(`${base}/api/rtp-source`, { method: 'POST' })).status, 404);
  }
  finally {
    server.close();
  }
});

test('a list acted on in vain is announced again at the next poll, even unchanged', async () => {
  const server = createServer((req, res) => {
    res.writeHead(200, { 'Content-Type': 'application/json' });
    res.end(JSON.stringify({ socket: null, inputs: [ input('kitchen') ] }));
  });
  await new Promise((r) => server.listen(0, '127.0.0.1', r));
  const inputs = new RouterInputs({ host: '127.0.0.1', apiPort: server.address().port, logger: quietLogger });
  let changes = 0;
  inputs.on('change', () => { changes += 1; });
  await inputs.poll();
  await inputs.poll();
  assert.equal(changes, 1);
  inputs.invalidate();
  await inputs.poll();
  assert.equal(changes, 2);
  server.close();
});

test('a stream whose port a Bluetooth bridge sends to is created anew, and no extra becomes "main"', async () => {
  const base = tmp();
  const calls = [];
  const router = {
    async adopt(port) {
      calls.push([ 'adopt', port ]);
      return { ok: false, status: 409, body: { message: 'the RTP source on port … is fed by the Bluetooth bridge' } };
    },
    async create(label) {
      calls.push([ 'create', label ]);
      return { ok: true, status: 201, body: { id: label.toLowerCase() } };
    },
  };
  const map = new InputMap({ file: path.join(base, 'inputs.json'), base }).load();
  const legacy = [
    { name: 'Musik', rtpPort: 46000, dialPort: 8098, controlPort: 8094 },
    { id: 'main', name: 'Main', rtpPort: 46003, dialPort: 8111, controlPort: 8131 },
  ];
  assert.equal((await handOver({ legacy, map, router, base, logger: quietLogger })).ok, true);
  assert.deepEqual(calls.map((c) => c[0]), [ 'adopt', 'create', 'adopt', 'create' ]);
  assert.equal(map.streamFor(input('musik'), '/run/x').primary, true);
  const extra = map.streamFor(input('main', 'Main'), '/run/x');
  assert.equal(extra.primary, false);
  assert.equal(extra.stateDir, path.join(base, 'streams', 'main-2'));
  // A new router input that happens to be called `main` does not take the original's state either.
  const fresh = new InputMap({ file: path.join(tmp(), 'inputs.json'), base }).load();
  assert.equal(fresh.streamFor(input('main'), '/run/x').stateDir, path.join(base, 'streams', 'input-main'));
});
