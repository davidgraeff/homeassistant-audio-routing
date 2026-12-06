// dialtheme.js: a YouTube Music DIAL launch is paired with the YouTube Music screen.

import assert from 'node:assert/strict';
import { test } from 'node:test';
import { musicLaunch, routeMusicLaunches } from '../dialtheme.js';
import { quietLogger } from './fakes.js';

test('a launch with topic=music names the YouTube Music theme, whatever theme it came with', () => {
  const r = musicLaunch('dialLaunch=watch&pairingCode=abc-123&theme=cl&topic=music');
  assert.equal(r.rerouted, true);
  assert.equal(r.from, 'cl');
  const params = new URLSearchParams(r.data);
  assert.equal(params.get('theme'), 'm');
  assert.equal(params.get('pairingCode'), 'abc-123');
  assert.equal(params.get('topic'), 'music');
});

test('a YouTube launch, and a launch that already says m, pass through untouched', () => {
  const yt = 'dialLaunch=watch&pairingCode=abc&theme=cl';
  assert.deepEqual(musicLaunch(yt), { data: yt, rerouted: false });
  const m = 'pairingCode=abc&theme=m&topic=music';
  assert.deepEqual(musicLaunch(m), { data: m, rerouted: false });
  assert.equal(musicLaunch(Buffer.from('pairingCode=x&theme=cl&topic=music')).rerouted, true);
});

test('the library\x27s launch is wrapped once and still reached', async () => {
  assert.equal(await routeMusicLaunches({ logger: quietLogger }), true);
  assert.equal(await routeMusicLaunches({ logger: quietLogger }), true, 'a second call does not wrap twice');
  const dist = new URL('.', import.meta.resolve('yt-cast-receiver')).href;
  const { default: YouTubeApp } = await import(new URL('lib/app/YouTubeApp.js', dist).href);
  assert.equal(YouTubeApp.prototype.launch.musicRouted, true);
});
